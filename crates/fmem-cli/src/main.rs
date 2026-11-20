//! `fmem` — enroll local systems and manage remote memory servers.
//!
//! One host can run several memory systems, each with its own keypair (trust
//! D15), so every command here is scoped to ONE system, named by its MCP port.
//! When a host runs exactly one, the port is inferred; when it runs several,
//! the command refuses rather than guesses — enrolling the wrong system binds
//! an immutable kind to the wrong keypair.
//!
//! # The login flow
//!
//! `fmem login` asks the console for a device authorization grant, prints a
//! short code, tries to open a browser, and polls. The code travels terminal →
//! human → browser; nothing is ever pasted back here. A headless box behaves
//! identically, because the code and URL are always printed whether or not a
//! browser opened.
//!
//! Correctness: Correct when a system is never enrolled under a guessed
//! identity, remote targets persist without credentials, and enrollment reports
//! only outcomes the server confirmed.
//! Last revised: 2026-10-20
//! Last changed: Added persistent search review and reserved relevant skills.
//! the gateway URL comes from the console, never from --console (t_982b7c43).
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

// Every module this used to declare now lives in the library beside it, so the
// menu bar agent drives the SAME enrollment rather than a second copy of it.
use fmem_cli::gateway::MemoryServer;
use fmem_cli::hook;
use fmem_cli::host::{group, hex, hostname, open_browser};
use fmem_cli::review;
use fmem_cli::{
    auth, device_auth, doctor, enrollment, gateway, harness, mcp, pack, remote, repair, search,
    selection, servers, settings, share, system,
};

use std::ffi::OsString;
use std::path::Path;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use ferrosa_memory_p2p::peer_cli;

/// What the CLI is for, grouped by the job someone arrives with.
///
/// Kept as one string rather than composed at runtime so it either reads well or does
/// not compile -- and so a test can assert on the exact text an operator sees.
const BEFORE_HELP: &str = "\
SETUP
  Sign this host in, and see what it has.

    fmem login                    enroll this memory system against your account
    fmem login --console <url>    enroll it with another console too (adds, keeps the first)
    fmem login list               every console each system is logged in with, and its gateway
    fmem auth login --host <gw>   store a gateway credential so `fmem remote add` can list
    fmem status                   what this host runs, and every console it is enrolled with
    fmem doctor                   why memory is not reaching each harness, link by link
    fmem devices                  the account's devices, as the gateway sees them
    fmem logout                   forget one enrollment record locally
    fmem harness setup            configure this machine's agent harnesses (no app, no daemon)

SERVERS
  Every memory server this host knows: local systems, console enrollments, HTTP remotes.

    fmem list                     all of them, default first, logged in or not
    fmem set default <id|name>    choose the default (--tenant <t> to pick a tenant on it)
    fmem config get default       print the default
    fmem set name <id|name> \"Studio\"   give one a human-readable name
    fmem set gateway <id> <url>   record the memory gateway of an enrollment
    fmem remote add <host>        add an HTTP remote, by hostname or URL, and list its servers
        fmem auth login --host gpu-memory.local --token <t>
        fmem remote add gpu-memory.local --name gpu
        fmem remote add https://memory.example:43971/mcp
    fmem remote remove <n>        remove one
    fmem list                     confirm what is left

  Ids are stable: local:43971, console.fmem.ai@43971, remote:gpu-memory.local.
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

SHARING
  Share the results of a query with another account. The results are FROZEN into the
  share, so a later re-index cannot change what the recipient was given.

    fmem share \"backpressure\" --to <account-id>           preview; sends nothing
    fmem share \"backpressure\" --to <account-id> --yes     send it
    fmem share \"backpressure\" --to <account-id> --expires 7d --limit 10 --yes
    fmem share \"backpressure\" --to <account-id> --index 2 --yes
    fmem share --revoke <share-id>                        take a share back

    fmem call note_share_read --arg share_id=<id>         read one shared with you

  A share always expires (30 days unless --expires says otherwise) and can be revoked.

SEALED PACKS
  Share a locked query set as a pack the recipient can read offline, with the server
  learning nothing: a pack is ciphertext by type.

    fmem pack keygen                                      generate a pack key
    fmem pack new \"backpressure in rust\" \
        --scope-tag rust --max-rows 50 --expires 30d \
        --to <learner-fingerprint> --key-file ~/.ferrosa/pack-key -o q.knp
    fmem pack info q.knp                                  the manifest; no key needed
    fmem pack open q.knp --key-file ~/.ferrosa/pack-key --as <your-fingerprint>
    fmem pack verify q.knp --key-file ~/.ferrosa/pack-key --as <your-fingerprint>

  Bounds, a scope and an expiry are required; an unbounded set is refused. Opening needs
  YOUR fingerprint, not the one recorded in the pack.

MEMORY
  Read and write what the server stores.

    fmem call find --arg query=Ferrosa           find entities
    fmem call ingest --arg content=\"...\" --arg entity_type=concept
    fmem call forget --arg entity_name=X         candidate-confirmed forgetting
    fmem call stats                              what the store holds
    fmem call config                             read or set runtime defaults

Run `fmem <command> --help` for the options of any command, and
`fmem search --help-weights` for the fusion weight names.";

#[derive(Debug, Parser)]
#[command(
    name = "fmem",
    about = "Ferrosa Memory from a shell: sign in, reach a server, search it",
    version,
    // Before the command list, because which command to run is the question an operator
    // arrives with. The flat list underneath answers "what exists", not "what do I do".
    before_help = BEFORE_HELP,
    // `after_help` would land below a long option list; this belongs at the top.
    after_long_help = BEFORE_HELP
)]
struct Cli {
    /// Console origin. Overrides FMEM_CONSOLE_URL and config/fmem.toml.
    #[arg(long, global = true)]
    console: Option<String>,

    /// Which memory system, by its MCP port.
    ///
    /// Optional when the host runs exactly one. Required when it runs several,
    /// because guessing binds an immutable kind to the wrong keypair.
    #[arg(long, global = true)]
    system: Option<u16>,

    #[command(subcommand)]
    command: Command,
}

impl Cli {
    /// The enrollment the global options name, for `selection`.
    fn choice(&self) -> selection::Choice {
        selection::Choice {
            console: self.console.clone(),
            system: self.system,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Any other command runs the `fmem-<name>` helper beside this binary or
    /// on PATH, with the global options first. A helper is how a plugin adds
    /// a command at install time; none is compiled in.
    #[command(external_subcommand)]
    External(Vec<OsString>),
    /// Enroll this memory system against an account.
    Login {
        /// Label for the device list. Defaults to `<hostname>:<port>`.
        #[arg(long)]
        label: Option<String>,
        /// Emit public enrollment events for a host coordinator; never open a browser
        /// here. Enrollment only.
        #[arg(long)]
        controller_events: bool,
        /// Enroll as a VM under this physical machine, not as another host. Enrollment
        /// only.
        #[arg(long)]
        parent_host_id: Option<uuid::Uuid>,
        /// Memory gateway URL to record when the console does not report one.
        ///
        /// The console's own answer always wins; a disagreeing value here is
        /// reported. With neither, the enrollment is recorded with no gateway and
        /// the login says so.
        #[arg(long)]
        gateway: Option<String>,
        /// `fmem login list` shows every console each system is logged in with.
        /// With no subcommand, `fmem login` logs in.
        #[command(subcommand)]
        action: Option<LoginAction>,
    },
    /// Show what this host's memory systems are, and whether they are enrolled.
    Status,
    /// Diagnose why memory is not working with an installed agent harness.
    ///
    /// Walks the chain each harness depends on and names the first link that is
    /// broken: the server, the harness's entry and the address it names, the paths
    /// that entry runs, the lifecycle hooks, the skill bundle, the two builds, and
    /// the process serving the port. Read-only: nothing is written, repaired or
    /// restarted, so the same command can be run again to confirm.
    ///
    /// On macOS it also checks this machine's Ferrosa services: launch agents,
    /// menu bar, memory server, control listener, enrollment and screen capture.
    ///
    /// Without `--fix` nothing is written. `--fix safe` applies the fixes that
    /// restore an intended state (reload, relaunch, restart, install skills);
    /// `--fix all` also those that rewrite a harness config or clear a revoked
    /// identity. Both re-probe and report what each fix achieved.
    ///
    /// Exit code 0 means nothing fails and nothing is unknown, 1 means something
    /// fails or could not be determined, 2 means the doctor itself could not run.
    Doctor {
        /// Only these harnesses, by the coordinator's id. Repeatable.
        #[arg(long)]
        harness: Vec<String>,
        /// The home whose harnesses to inspect. Defaults to this account's.
        #[arg(long)]
        home: Option<std::path::PathBuf>,
        /// `text` (the default) or `json` (desktop-onboarding contract, schema 1).
        #[arg(long, default_value = "text", value_name = "FORMAT")]
        format: String,
        /// Apply fixes: `safe`, or `all` to include consent fixes.
        #[arg(long, value_name = "safe|all")]
        fix: Option<String>,
        /// The directory `/Library` is read under. Defaults to `/`.
        #[arg(long, default_value = "/", value_name = "DIR")]
        system_root: std::path::PathBuf,
    },
    /// Fix what `doctor` reports, naming the risk class of every action.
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
    /// List the account's devices, as the gateway sees them.
    ///
    /// Authenticated by SIGNING with this system's device key — there is no API
    /// key on this path. Doubles as the check that the enrollment actually works
    /// against the gateway, not merely that a record was written locally.
    Devices,
    /// Forget this system's enrollment record LOCALLY.
    ///
    /// Does not revoke anything. A device cannot un-enroll itself server-side by
    /// design — that would let a compromised machine erase its own audit trail.
    Logout,
    /// Walk this machine's agent harnesses to a working memory configuration.
    ///
    /// The terminal equivalent of the app's Set Up Agents screen: it shows what
    /// each detected harness would get — the `ferrosa-memory` and `forge` MCP
    /// servers, the lifecycle hooks, the skill bundle — then asks, applies, and
    /// re-reads the configuration to say whether it worked.
    ///
    /// It writes nothing itself. The MCP servers are written by
    /// `ferrosa-coordinator harness apply`, the hooks by
    /// `scripts/install-agent-hooks.py`; neither the coordinator daemon nor the
    /// desktop app is needed.
    #[command(after_help = "Examples:
  fmem harness setup                     what is installed here, then ask
  fmem harness setup --yes               configure without asking (installers, tests)
  fmem harness setup --harness codex     one harness; repeat the flag for more
  fmem harness setup --home /home/vm     configure another account's home
  fmem harness setup --yes --hooks-installer ./scripts/install-agent-hooks.py

Nothing is written until it is confirmed. With no terminal attached, a run refuses
without --yes rather than reading EOF as consent.

The last step re-reads every harness's configuration and exits non-zero when one of
them is not configured. The skill bundle is installed by docs/install-memory.sh, not
by this command, and the report says so rather than claiming it.")]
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
    /// Authenticate to a platform gateway and store the credential locally.
    ///
    /// `fmem auth login` files a token under the Ferrosa config directory, and
    /// `fmem remote add <host>` then uses it to list the memory servers that
    /// account can reach on that gateway.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// List every memory server this host knows, default first.
    ///
    /// Local systems (by MCP port), console enrollments and HTTP remotes, whether
    /// or not they are logged in. Then, if the selected enrollment has a gateway,
    /// the account's memory servers as that gateway lists them.
    List,
    /// Set a property of a memory server: the default, a name, a gateway.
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
    /// Manage remote memory systems.
    ///
    /// `fmem remote add <host>` records the remote and then contacts its gateway,
    /// authenticating with the credential `fmem auth login` stored, to list the
    /// memory servers this account can reach. With no stored credential the
    /// remote is still recorded and the command says how to authenticate.
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },
    /// Enrol capability providers and grant harnesses their tools
    /// (`config/broker.toml`).
    Broker {
        #[command(subcommand)]
        command: fmem_cli::broker::BrokerCommand,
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
    /// Share the results of a query with another account.
    ///
    /// The results are FROZEN into the share: the recipient reads the snapshot, not a
    /// live view, so a later re-index cannot change what they were given. The share
    /// expires and can be revoked.
    ///
    /// Nothing is sent without --yes: the default prints exactly what would leave.
    #[command(after_help = "Examples:
  fmem share \"backpressure\" --to <account-id>            preview only
  fmem share \"backpressure\" --to <account-id> --yes      send it
  fmem share \"backpressure\" --to <account-id> --expires 7d --limit 10 --yes
  fmem share \"backpressure\" --to <account-id> --index 2 --yes    just result 2
  fmem share --revoke <share-id>                          revoke a share

Expiry:
  30d, 12h, 90m, or a timestamp like 2030-01-01T00:00:00Z. Defaults to 30 days; a share
  with no expiry would be a permanent disclosure of that day's index.")]
    Share {
        /// The query whose results are shared. Omit with --revoke.
        query: Option<String>,
        /// The recipient account id (a UUID).
        #[arg(long = "to", value_name = "ACCOUNT_ID")]
        recipient: Option<String>,
        /// How long the share lasts: 30d, 12h, 90m, or an RFC 3339 timestamp.
        #[arg(long)]
        expires: Option<String>,
        /// Share only the Nth result, numbered as `fmem search` prints them.
        #[arg(long)]
        index: Option<usize>,
        /// Include at most this many results.
        #[arg(long)]
        limit: Option<usize>,
        /// Revoke an existing share by its id, instead of creating one.
        #[arg(long, value_name = "SHARE_ID")]
        revoke: Option<String>,
        /// Actually send. Without it, print what would be sent and stop.
        #[arg(long)]
        yes: bool,
        /// Restrict which retrieval leg answers the query.
        #[arg(long)]
        bm25: bool,
        #[arg(long)]
        fts: bool,
        #[arg(long)]
        vec: bool,
        /// The MCP endpoint. Defaults to the configured server.
        #[arg(long)]
        endpoint: Option<String>,
        /// Print the server's raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Build a locked query set and seal it into a pack another account can read offline.
    ///
    /// The pack is ciphertext: it carries the query and its bounds, sealed under a key
    /// derived from your identity and the recipient's. The server that stores or forwards
    /// it learns nothing about the contents.
    #[command(after_help = "Examples:
  fmem pack keygen                                  generate a key at ~/.ferrosa/pack-key
  fmem pack new \"backpressure in rust\" \
      --scope-tag rust --max-rows 50 --expires 30d \
      --to <learner-fingerprint> --key-file ~/.ferrosa/pack-key -o q.knp
  fmem pack info q.knp                              the manifest; safe, needs no key
  fmem pack open q.knp --key-file ~/.ferrosa/pack-key --as <your-fingerprint>
  fmem pack verify q.knp --key-file ~/.ferrosa/pack-key --as <your-fingerprint>

Bounds are required: a locked set with no row bound, no derivation bound, no scope or no
expiry is refused. An unbounded read over a pack you are not watching is the failure this
shape exists to prevent.
Sealing is not reading: `open` needs YOUR fingerprint, not the one recorded in the pack.")]
    Pack {
        #[command(subcommand)]
        command: PackCommand,
    },
    /// Inspect or persist search settings for every agent attached to this server.
    Tune {
        #[command(subcommand)]
        command: TuneCommand,
        #[arg(long, global = true)]
        endpoint: Option<String>,
    },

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
enum PackCommand {
    /// Generate a pack key and write it, readable only by you.
    Keygen {
        /// Where to write it. Defaults to ~/.ferrosa/pack-key.
        #[arg(short, long)]
        out: Option<std::path::PathBuf>,
        /// Do not overwrite an existing key.
        #[arg(long)]
        no_clobber: bool,
    },
    /// Build a locked query set and seal it into a pack file.
    New {
        /// The query to lock.
        query: String,
        /// Traversal scope: a tag the query may read. Repeatable, and required.
        #[arg(long = "scope-tag", value_name = "TAG")]
        scope_tags: Vec<String>,
        /// Hard cap on result rows. Required.
        #[arg(long)]
        max_rows: u64,
        /// Hard cap on derivation work. Defaults to --max-rows times 200.
        #[arg(long)]
        max_derivation_cost: Option<u64>,
        /// Allowed output fields. Repeatable.
        #[arg(long = "output", value_name = "FIELD")]
        outputs: Vec<String>,
        /// How long the set stays current: 30d, 12h, 90m, or a timestamp. Required.
        #[arg(long)]
        expires: String,
        /// The recipient learner's public-key fingerprint.
        #[arg(long = "to", value_name = "FINGERPRINT")]
        recipient: String,
        /// The key used to seal. Required: there is no default key.
        #[arg(long, value_name = "PATH")]
        key_file: std::path::PathBuf,
        /// The namespace carried in the pack's provenance.
        #[arg(long, default_value = "default")]
        namespace: String,
        /// Where to write the pack.
        #[arg(short, long)]
        out: std::path::PathBuf,
    },
    /// Print a pack's manifest. Needs no key: the manifest holds no plaintext.
    Info {
        /// The pack file.
        pack: std::path::PathBuf,
        /// Print the manifest as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Open a pack and print the locked set inside it.
    Open {
        /// The pack file.
        pack: std::path::PathBuf,
        /// The key it was sealed under.
        #[arg(long, value_name = "PATH")]
        key_file: std::path::PathBuf,
        /// YOUR fingerprint: the learner identity the pack was sealed for.
        #[arg(long = "as", value_name = "FINGERPRINT")]
        reader: String,
    },
    /// Check that a pack opens and its contents are intact, printing nothing else.
    Verify {
        /// The pack file.
        pack: std::path::PathBuf,
        /// The key it was sealed under.
        #[arg(long, value_name = "PATH")]
        key_file: std::path::PathBuf,
        /// YOUR fingerprint: the learner identity the pack was sealed for.
        #[arg(long = "as", value_name = "FINGERPRINT")]
        reader: String,
    },
}

#[derive(Debug, Subcommand)]
enum AuthCommand {
    /// Store a gateway credential that `fmem remote add` uses to list memory servers.
    ///
    /// The token is read from --token, or from one line on stdin, and written
    /// owner-only (0600) to `~/.ferrosa/config/credentials.toml` under the host's
    /// origin. It is filed by origin, so `--host gateway.example` and
    /// `--host https://gateway.example/` are the same credential.
    ///
    /// A browser sign-in — the OIDC authorization-code flow with a PKCE loopback
    /// redirect — is the follow-on end state. It needs a console-side redirect
    /// that does not exist yet, so today this stores a token you already hold.
    #[command(after_help = "Examples:
  fmem auth login --host maas-dev-v2-gateway.fly.dev --token \"$FMEM_TOKEN\"
  printf '%s' \"$FMEM_TOKEN\" | fmem auth login --host maas-dev-v2-gateway.fly.dev
  fmem remote add maas-dev-v2-gateway.fly.dev

The token is sent as `Authorization: Bearer <token>` and never appears in output,
logs, or a URL. A 401 is reported as an authentication failure, not as an empty
list of servers.")]
    Login {
        /// Gateway host or URL, e.g. maas-dev-v2-gateway.fly.dev.
        #[arg(long)]
        host: String,
        /// The access token. If omitted, one line is read from stdin.
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum RemoteCommand {
    /// Add a remote server by host or URL, and list the memory servers it exposes.
    ///
    /// The remote is recorded first. Then, if a credential for that host is
    /// stored (`fmem auth login`), the gateway is contacted and the memory
    /// servers this account can reach are printed. A 401 is an authentication
    /// failure and exits non-zero; a 403 says the credential kind is not
    /// permitted here, which re-authenticating will not fix.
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
    /// Store the HTTP Basic credential the memory mux uses for a remote.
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
        /// and has a credential file the mux will read. Exits 1 naming what is
        /// missing.
        #[arg(long)]
        check_upstream: bool,
    },
}

#[derive(Debug, Subcommand)]
enum LoginAction {
    /// Every console each local memory system (or `--system`) is logged in
    /// with: console, gateway and where it came from, account, device, label,
    /// and which enrollment is the default.
    List,
}

/// `fmem harness`, grouped by the walk it runs.
#[derive(Debug, Subcommand)]
enum HarnessCommand {
    /// Show what each harness would get, ask, apply, then verify.
    Setup {
        /// Harness id to configure, e.g. claude-code or codex. Repeatable.
        ///
        /// With none, every harness detected on this machine. The ids are the
        /// coordinator's: the plan it prints names them, and they are passed
        /// back to it unchanged.
        #[arg(long = "harness", value_name = "NAME")]
        harnesses: Vec<String>,
        /// The home to configure. Defaults to this account's own.
        #[arg(long, value_name = "DIR")]
        home: Option<std::path::PathBuf>,
        /// Apply without asking. Required when stdin is not a terminal.
        #[arg(long)]
        yes: bool,
        /// The `ferrosa-coordinator` to ask for the plan and to apply it.
        /// Defaults to the one on PATH, else the one a product install puts in
        /// `~/.ferrosa/bin`.
        #[arg(long, value_name = "PATH")]
        coordinator: Option<std::path::PathBuf>,
        /// The `install-agent-hooks.py` to run. Defaults to the one shipped
        /// beside the binary.
        #[arg(long, value_name = "PATH")]
        hooks_installer: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum SetCommand {
    /// Make a memory server the default, by id or name.
    Default {
        /// Server id (see `fmem list`) or its name.
        server: String,
        /// A tenant on that server, by name or short id. Stored as given; it is
        /// not yet validated against the server.
        #[arg(long)]
        tenant: Option<String>,
    },
    /// Give a memory server a human-readable name. An empty name clears it.
    Name {
        /// Server id or current name.
        server: String,
        /// The new name.
        name: String,
    },
    /// Record the memory gateway URL of a console enrollment.
    ///
    /// For an enrollment whose console did not report one, including every
    /// enrollment made before fmem recorded gateways.
    Gateway {
        /// Enrollment id (e.g. console.fmem.ai@43971) or its name.
        server: String,
        /// The gateway origin, e.g. `https://gateway.example`.
        url: String,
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
    /// Print the default memory server: id, name, kind, and tenant if set.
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

    let result = match &cli.command {
        Command::External(args) => run_helper(&cli, args),
        Command::Login {
            action: Some(LoginAction::List),
            ..
        } => login_list(&cli, &root),
        Command::Login {
            label,
            controller_events,
            parent_host_id,
            gateway,
            action: None,
        } => {
            login(
                &cli,
                &root,
                LoginOptions {
                    label: label.as_deref(),
                    controller_events: *controller_events,
                    parent_host_id: parent_host_id.as_ref(),
                    gateway: gateway.as_deref(),
                },
            )
            .await
        }
        Command::Status => status(&cli, &root),
        Command::Doctor {
            harness,
            home,
            format,
            fix,
            system_root,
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
            let fix = match fix.as_deref() {
                None => None,
                Some("safe") => Some(doctor::contract::FixMode::Safe),
                Some("all") => Some(doctor::contract::FixMode::All),
                Some(other) => {
                    eprintln!("fmem doctor: --fix takes `safe` or `all`, not {other:?}");
                    std::process::exit(2);
                }
            };
            let code = doctor::run(&doctor::Options {
                home: home.clone(),
                harnesses: harness.clone(),
                json,
                fix,
                system_root: system_root.clone(),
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
        Command::Devices => devices(&cli, &root).await,
        Command::Logout => logout(&cli, &root),
        Command::Auth { command } => auth_command(&root, command),
        Command::List => list(&cli, &root).await,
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
        Command::Pack { command } => pack_command(command).await,
        Command::Share { .. } => share_command(&cli).await,
        Command::Remote { command } => remote_command(&root, command).await,
        Command::Broker { command } => {
            fmem_cli::broker::run(&root, command, &mut std::io::stdin().lock())
        }
    };
    let controller_was_requested = matches!(
        &cli.command,
        Command::Login {
            controller_events: true,
            ..
        }
    );
    if controller_was_requested && result.is_err() {
        // Errors can include HTTP bodies. Never forward them across the guest boundary.
        println!("FERROSA_ENROLLMENT {{\"state\":\"failed\"}}");
    }
    result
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
    let helper = fmem_cli::helpers::locate(&name)?;
    let mut command = std::process::Command::new(&helper);
    command.args(cli.choice().to_args()).args(rest);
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
            coordinator,
            hooks_installer,
        } => harness::setup(&harness::Setup {
            harnesses: harnesses.clone(),
            home: home.clone(),
            assume_yes: *yes,
            coordinator: coordinator.clone(),
            hooks_installer: hooks_installer.clone(),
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
        SetCommand::Default { server, tenant } => {
            servers::set_default(root, server, tenant.as_deref())
        }
        SetCommand::Name { server, name } => servers::set_name(root, server, name),
        SetCommand::Gateway { server, url } => servers::set_gateway(root, server, url),
    }
}

/// List every known memory server, then the account catalog of the selected
/// enrollment when it has a gateway.
///
/// Catalog membership identifies a target but does not authorize a WebRTC session.
async fn list(cli: &Cli, root: &Path) -> Result<()> {
    let registry = servers::load(root)?;
    let known = servers::inventory(root, &registry)?;
    print!("{}", servers::render(&known, &registry));
    println!();

    let mut selected = match selection::select_enrollment(&cli.choice(), root, &registry) {
        Ok(selected) => selected,
        Err(reason) => {
            println!("Account memory servers unavailable: {reason}");
            return Ok(());
        }
    };
    let gateway = match selection::ensure_gateway(&mut selected).await {
        Ok(gateway) => gateway,
        Err(reason) => {
            println!("Account memory servers unavailable: {reason}");
            return Ok(());
        }
    };
    let body = signed_get(&selected.identity, &gateway, "/v1/memory-servers").await?;
    let servers: Vec<MemoryServer> = serde_json::from_str(&body)
        .context("the gateway returned something that is not a memory-server catalog")?;

    println!(
        "Account memory servers via {} (WebRTC):",
        selected.record.server_id()
    );
    if servers.is_empty() {
        println!("  No memory servers are available on this account.");
    } else {
        let short_ids = memory_server_short_ids(&servers);
        for (server, short_id) in servers.iter().zip(short_ids) {
            let seen = server.last_seen_at.as_deref().unwrap_or("unknown");
            println!(
                "  {short_id:<32} {:<24} account {}  {}  last seen {seen}  {}",
                server.label,
                server
                    .account_id
                    .simple()
                    .to_string()
                    .get(..8)
                    .unwrap_or("????????"),
                server.fingerprint,
                server.control_authorization,
            );
            println!("    Use as endpoint: ferrosa-webrtc://{short_id}");
        }
        println!("  A listed server still requires an authorized Fleet WebRTC session.");
    }
    Ok(())
}

/// GET `path` on `gateway`, signed with the device key. Any refusal, and a
/// body that cannot be read, is an error rather than an empty answer.
async fn signed_get(
    identity: &ferrosa_memory_core::remote_identity::InstanceSigningIdentity,
    gateway: &str,
    path: &str,
) -> Result<String> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("the system clock is before 1970; a signed request would be refused")?
        .as_secs();
    let timestamp = i64::try_from(timestamp).context("the system clock is out of range")?;
    let nonce = uuid::Uuid::new_v4().to_string();
    let signed = ferrosa_memory_p2p::device_request::sign_request(
        identity, "GET", path, b"", timestamp, &nonce,
    );
    let client = fmem_cli::http_client()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .context("building the HTTP client")?;
    let request = signed.pairs().into_iter().fold(
        client.get(format!("{gateway}{path}")),
        |request, (name, value)| request.header(name, value),
    );
    let response = request
        .send()
        .await
        .with_context(|| format!("GET {gateway}{path}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .with_context(|| format!("reading the response to GET {gateway}{path}"))?;
    if !status.is_success() {
        anyhow::bail!(
            "the memory gateway {gateway} refused this device ({status}): {}",
            body.trim()
        );
    }
    Ok(body)
}

/// Use eight hex characters when unique; expand colliding prefixes to the full UUID.
fn memory_server_short_ids(servers: &[MemoryServer]) -> Vec<String> {
    let full_ids: Vec<String> = servers
        .iter()
        .map(|server| server.device_id.simple().to_string())
        .collect();
    full_ids
        .iter()
        .map(|candidate| {
            let prefix = candidate.get(..8).unwrap_or(candidate);
            let collision = full_ids
                .iter()
                .filter(|other| other.starts_with(prefix))
                .count()
                > 1;
            if collision {
                candidate.clone()
            } else {
                prefix.to_owned()
            }
        })
        .collect()
}

/// What `fmem login` was asked to do, beyond the global flags.
struct LoginOptions<'a> {
    label: Option<&'a str>,
    controller_events: bool,
    parent_host_id: Option<&'a uuid::Uuid>,
    gateway: Option<&'a str>,
}

/// Enroll one memory system with one console.
///
/// A system already enrolled with OTHER consoles keeps those enrollments; this
/// adds one, with the same device key. Only an enrollment with THIS console
/// already on disk stops the login, because enrolling twice with one console
/// creates a second device row for one system.
async fn login(cli: &Cli, root: &Path, options: LoginOptions<'_>) -> Result<()> {
    let system = system::resolve(root, cli.system)?;

    // Refused, not defaulted. `settings` used to hand back the development
    // console when nothing was configured, so a machine with an unreadable
    // config enrolled against the wrong control plane and SUCCEEDED. Sign-in
    // stops here instead, and the error names every place that was consulted.
    let console = settings::console_url(root, cli.console.as_deref())
        .context("cannot sign in without a console")?;

    // Reported before anything is sent. An operator who is pointed at the wrong
    // control plane has to be able to see it BEFORE enrolling, because
    // enrollment is not undoable.
    println!(
        "console:  {} ({})",
        console.value,
        console.source.describe()
    );
    println!("system:   MCP port {}", system.port);

    let key_path = system.key_path(root);
    let identity = load_or_create_identity(&key_path)?;
    let public = identity.public_identity();
    let fingerprint = public.public_key_fingerprint.0.clone();
    let public_hex = hex(&public.public_key);

    if already_enrolled(
        root,
        &system,
        &fingerprint,
        &console.value,
        options.controller_events,
    )
    .await?
    {
        return Ok(());
    }

    let label = options
        .label
        .map(str::to_string)
        .unwrap_or_else(|| system.default_label(&hostname()));

    println!("label:    {label}");
    println!("kind:     memory");
    println!("identity: {}", group(&fingerprint));
    println!();

    let client = fmem_cli::http_client()
        .build()
        .context("building the HTTP client")?;

    let grant = match options.parent_host_id {
        Some(parent) => {
            device_auth::start_vm(&client, &console.value, &public_hex, &label, *parent).await?
        }
        None => device_auth::start(&client, &console.value, &public_hex, &label, "memory").await?,
    };
    if options.controller_events {
        println!(
            "FERROSA_ENROLLMENT {}",
            grant.controller_event(&fingerprint)
        );
    }

    // Printed BEFORE any browser is attempted, and printed whether or not one
    // opens. A headless machine and a desktop must show the operator the same
    // thing; making the terminal output conditional on a browser is how the
    // headless case ends up unusable.
    println!("  Your code:  {}", grant.user_code);
    println!("  Go to:      {}", grant.verification_uri);
    println!();
    println!("  Or open:    {}", grant.verification_uri_complete);
    println!();

    match if options.controller_events {
        Ok(false)
    } else {
        open_browser(&grant.verification_uri_complete)
    } {
        Ok(true) => println!("  (a browser should have opened)"),
        Ok(false) | Err(_) => {
            println!("  (could not open a browser here — use the code above)");
        }
    }
    println!();
    println!("Waiting for approval...");

    let enrolled = device_auth::wait_for_approval(&client, &console.value, &grant, |_| {}).await?;

    // The gateway derives the fingerprint from the key we sent. If it reports a
    // different one, something is wrong with the binding and recording it would
    // create a local record that can never authenticate.
    if !enrolled.fingerprint.eq_ignore_ascii_case(&fingerprint) {
        anyhow::bail!(
            "the gateway enrolled fingerprint {} but this system's key is {}. \
             Nothing was recorded locally.",
            group(&enrolled.fingerprint),
            group(&fingerprint)
        );
    }

    // The gateway is what the CONSOLE says, never the console's own origin.
    let environment = std::env::var("FMEM_GATEWAY_URL").ok();
    let gateway = enrollment::choose_gateway(
        enrolled
            .memory_gateway_url
            .as_deref()
            .or(grant.memory_gateway_url.as_deref()),
        options.gateway,
        environment.as_deref(),
    );
    for warning in &gateway.warnings {
        eprintln!("fmem: WARNING: {warning}");
    }

    let record = enrollment::EnrollmentRecord {
        enrollment: enrollment::Enrollment {
            contract: enrollment::CONTRACT.to_string(),
            system_port: system.port,
            device_id: enrolled.device_id.clone(),
            fingerprint: enrolled.fingerprint.clone(),
            kind: "memory".to_string(),
            label,
            email: enrolled.email.clone(),
            console_url: console.value.clone(),
        },
        gateway_url: gateway.url.clone(),
        gateway_source: gateway.source,
    };
    finish_login(
        root,
        &system,
        &record,
        &fingerprint,
        options.controller_events,
    )
}

/// Report an enrollment this system already has with `console`, and any it
/// has with others. Returns whether the login should stop here.
///
/// An existing enrollment with this console that has no recorded gateway is
/// refreshed from the console (`GET /v1/device-auth/config`) instead of only
/// being reported — that is the one thing a repeat login can usefully do.
///
/// A diverged or unreadable record stops the login with an error: it reads as
/// "enrolled" from every other angle, and adding beside it would hide it.
async fn already_enrolled(
    root: &Path,
    system: &system::MemorySystem,
    fingerprint: &str,
    console: &str,
    controller_events: bool,
) -> Result<bool> {
    let existing = enrollment::load_all(root, system, Some(fingerprint))?;
    if let Some(problem) = existing.iter().find_map(|l| l.problem.as_ref()) {
        return Err(anyhow::anyhow!("{problem}"))
            .context("fix the existing enrollment record before enrolling again");
    }
    let usable: Vec<(&enrollment::Located, &enrollment::EnrollmentRecord)> = existing
        .iter()
        .filter_map(|l| l.usable().map(|r| (l, r)))
        .collect();
    if let Some((located, already)) = usable
        .iter()
        .find(|(_, r)| enrollment::same_console(&r.enrollment.console_url, console))
    {
        let mut shown = (*already).clone();
        if shown.gateway_url.is_none() {
            let client = fmem_cli::http_client()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .context("building the HTTP client")?;
            match selection::backfill_or_explain(&client, &located.path, &shown).await {
                Ok(updated) => shown = updated,
                Err(reason) => eprintln!("fmem: WARNING: {reason}"),
            }
        }
        if controller_events {
            print_controller_enrolled(&shown.enrollment);
        }
        println!();
        println!("Already enrolled with {console}.");
        print_enrollment(&shown);
        println!();
        println!("To enroll with this console again, revoke the device first, then run");
        println!("  fmem logout --console {console}");
        return Ok(true);
    }
    if !usable.is_empty() {
        println!(
            "also:     already enrolled with {} (kept; this adds another)",
            usable
                .iter()
                .map(|(_, r)| r.server_id())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(false)
}

/// `fmem login list`: every console each system is logged in with.
fn login_list(cli: &Cli, root: &Path) -> Result<()> {
    let registry = servers::load(root)?;
    let default = registry.default.as_ref().map(|d| d.server.as_str());
    let systems = match cli.system {
        Some(port) => vec![system::MemorySystem {
            port,
            config_path: None,
        }],
        None => servers::known_systems(root)?,
    };
    if systems.is_empty() {
        println!("No memory systems under {}.", root.display());
        return Ok(());
    }
    println!("Default memory server: {}", default.unwrap_or("none set"));
    for system in systems {
        println!();
        println!("MCP port {}  ({})", system.port, system.server_id());
        let key_path = system.key_path(root);
        let fingerprint = if key_path.exists() {
            let identity = peer_cli::load_identity(&key_path)
                .with_context(|| format!("reading {}", key_path.display()))?;
            Some(identity.public_identity().public_key_fingerprint.0)
        } else {
            println!("  no device key yet — not logged in to any console");
            None
        };
        let located = enrollment::load_all(root, &system, fingerprint.as_deref())?;
        if located.is_empty() && fingerprint.is_some() {
            println!(
                "  not logged in to any console — run `fmem login --system {}`",
                system.port
            );
        }
        for found in &located {
            print_login_entry(found, default);
        }
    }
    Ok(())
}

/// One enrollment in `fmem login list`.
fn print_login_entry(found: &enrollment::Located, default: Option<&str>) {
    let Some(record) = &found.record else {
        if let Some(problem) = &found.problem {
            println!("  PROBLEM: {problem}");
        }
        return;
    };
    let id = record.server_id();
    let marker = if default == Some(id.as_str()) {
        "*"
    } else {
        " "
    };
    let flag = if default == Some(id.as_str()) {
        "  [default]"
    } else {
        ""
    };
    println!("{marker} {id}{flag}");
    if let Some(problem) = &found.problem {
        println!("    PROBLEM   {problem}");
    }
    let e = &record.enrollment;
    println!("    console   {}", e.console_url);
    match (&record.gateway_url, record.gateway_source) {
        (Some(url), Some(source)) => println!("    gateway   {url} ({})", source.describe()),
        (Some(url), None) => println!("    gateway   {url}"),
        (None, _) => println!(
            "    gateway   NO GATEWAY YET — `fmem devices` asks the console for it, or \
             `fmem set gateway {id} <url>`"
        ),
    }
    println!(
        "    account   {}",
        e.email.as_deref().unwrap_or("(none reported)")
    );
    println!(
        "    device    {}",
        e.device_id.get(..8).unwrap_or(&e.device_id)
    );
    println!("    label     {}", e.label);
}

/// Write a just-approved enrollment, report it, and make it the default when
/// no default exists yet.
fn finish_login(
    root: &Path,
    system: &system::MemorySystem,
    record: &enrollment::EnrollmentRecord,
    fingerprint: &str,
    controller_events: bool,
) -> Result<()> {
    let path = enrollment::add(root, system, record)?;
    if controller_events {
        print_controller_enrolled(&record.enrollment);
    }

    println!();
    println!("Enrolled with {}.", record.enrollment.console_url);
    print_enrollment(record);
    println!("  record    {}", path.display());

    let all: Vec<String> = enrollment::load_all(root, system, Some(fingerprint))?
        .iter()
        .filter_map(enrollment::Located::usable)
        .map(enrollment::EnrollmentRecord::server_id)
        .collect();
    if all.len() > 1 {
        println!();
        println!(
            "MCP port {} is now enrolled with {} consoles: {}",
            system.port,
            all.len(),
            all.join(", ")
        );
    }

    let mut registry = servers::load(root)?;
    if registry.default.is_none() {
        registry.default = Some(servers::DefaultSelection {
            server: record.server_id(),
            tenant: None,
        });
        servers::save(root, &registry)?;
        println!();
        println!(
            "{} is now the default memory server (none was set). Change it with \
             `fmem set default <id|name>`.",
            record.server_id()
        );
    }
    Ok(())
}

/// A completed enrollment is not a claim that the runtime is healthy or connected.
fn print_controller_enrolled(record: &enrollment::Enrollment) {
    println!(
        "FERROSA_ENROLLMENT {}",
        serde_json::json!({
            "state": "enrolled", "device_id": record.device_id,
            "fingerprint": record.fingerprint,
        })
    );
}

/// Show every system on this host and every console it is enrolled with.
fn status(cli: &Cli, root: &Path) -> Result<()> {
    let systems = match cli.system {
        Some(port) => vec![system::MemorySystem {
            port,
            config_path: None,
        }],
        None => system::discover(root)?,
    };

    if systems.is_empty() {
        println!("No memory systems configured under {}.", root.display());
        return Ok(());
    }

    for system in systems {
        println!("MCP port {}  ({})", system.port, system.server_id());
        let key_path = system.key_path(root);
        if !key_path.exists() {
            println!(
                "  no device key yet — run `fmem login --system {}`",
                system.port
            );
            println!();
            continue;
        }
        let identity = peer_cli::load_identity(&key_path)
            .with_context(|| format!("reading {}", key_path.display()))?;
        let fingerprint = identity.public_identity().public_key_fingerprint.0;
        println!("  identity  {}", group(&fingerprint));

        let located = enrollment::load_all(root, &system, Some(&fingerprint))?;
        if located.is_empty() {
            println!("  not enrolled — run `fmem login --system {}`", system.port);
        }
        for found in &located {
            println!();
            match (&found.record, &found.problem) {
                (Some(record), None) => {
                    println!("  enrollment {}", record.server_id());
                    print_enrollment(record);
                }
                // Surfaced, not swallowed: a divergent record is exactly the
                // state an operator needs to know about, and it reads as
                // "enrolled" from every other angle.
                (_, Some(problem)) => println!("  PROBLEM: {problem}"),
                (None, None) => println!("  PROBLEM: {} is empty", found.path.display()),
            }
        }
        println!();
    }
    Ok(())
}

/// List the account's devices, signing the request with this system's key.
///
/// Sent to the selected enrollment's recorded memory gateway. `--console`
/// selects WHICH enrollment; it is never the gateway itself (the console
/// origin fronts pairing and the device grant only).
async fn devices(cli: &Cli, root: &Path) -> Result<()> {
    let registry = servers::load(root)?;
    let mut selected = selection::select_enrollment(&cli.choice(), root, &registry)?;
    let mine = selected.identity.public_identity().public_key_fingerprint.0;
    let gateway = selection::ensure_gateway(&mut selected).await?;
    let body = signed_get(&selected.identity, &gateway, "/v1/devices").await?;

    let listed: Vec<serde_json::Value> = serde_json::from_str(&body)
        .context("the gateway returned something that is not a device list")?;
    if listed.is_empty() {
        println!("No devices on this account.");
        return Ok(());
    }
    for device in listed {
        let fingerprint = device
            .get("fingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // Marked, because several systems on one host carry similar labels and
        // the operator needs to know which row is the machine they are on.
        let marker = if fingerprint.eq_ignore_ascii_case(&mine) {
            " <- this system"
        } else {
            ""
        };
        let revoked = if device.get("revoked_at").is_some_and(|v| !v.is_null()) {
            "  REVOKED"
        } else {
            ""
        };
        // The device id is printed because it is what the gateway and every
        // listener log line refer to. Without it, correlating "controller
        // device 2320ee44" against a row in this list means asking the server
        // again by hand.
        println!(
            "{:<8} {:<24} {:<38} {}{}{}",
            // Absent kind is shown as such rather than as "control": the
            // gateway defaults it, but a blank here means this gateway did not
            // report one, which is a different fact.
            device
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("(none)"),
            device.get("label").and_then(|v| v.as_str()).unwrap_or(""),
            device
                .get("device_id")
                .and_then(|v| v.as_str())
                .unwrap_or("(no id)"),
            group(fingerprint),
            marker,
            revoked
        );
        // Topology, when the gateway reports it. Without this line a VM and
        // the host it runs on printed identically, and whether the gateway
        // had recorded the relationship at all could not be seen from here.
        let machine_type = device.get("machine_type").and_then(|v| v.as_str());
        let parent = device.get("parent_host_id").and_then(|v| v.as_str());
        if machine_type.is_some() || parent.is_some() {
            println!(
                "         {} on {}",
                machine_type.unwrap_or("(no machine type)"),
                parent.unwrap_or("(no parent host)")
            );
        }
    }
    Ok(())
}

/// Forget one local enrollment record. Server-side enrollment is untouched.
///
/// With several enrollments, `--console` names the one to forget; without it
/// the command refuses rather than guess which control plane to drop.
fn logout(cli: &Cli, root: &Path) -> Result<()> {
    let system = system::resolve(root, cli.system)?;
    let located = enrollment::load_all(root, &system, None)?;
    if located.is_empty() {
        println!("No local enrollment record for MCP port {}.", system.port);
        return Ok(());
    }
    let describe = |l: &enrollment::Located| {
        l.record.as_ref().map_or_else(
            || l.path.display().to_string(),
            |r| r.enrollment.console_url.clone(),
        )
    };
    let target = match cli.console.as_deref() {
        Some(console) => located
            .iter()
            .find(|l| {
                l.record
                    .as_ref()
                    .is_some_and(|r| enrollment::same_console(&r.enrollment.console_url, console))
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "MCP port {} has no enrollment with {console}; it has: {}",
                    system.port,
                    located.iter().map(describe).collect::<Vec<_>>().join(", ")
                )
            })?,
        None => match located.as_slice() {
            [one] => one,
            several => anyhow::bail!(
                "MCP port {} is enrolled with several consoles ({}). Name the one to forget \
                 with --console <url>.",
                system.port,
                several.iter().map(describe).collect::<Vec<_>>().join(", ")
            ),
        },
    };
    let id = target
        .record
        .as_ref()
        .map(enrollment::EnrollmentRecord::server_id);
    let promoted = enrollment::remove(root, &system, &target.path)?;
    println!(
        "Forgot the local enrollment record {} for MCP port {}.",
        describe(target),
        system.port
    );
    if let Some(promoted) = promoted {
        println!(
            "The enrollment with {promoted} is now this system's primary record ({}).",
            system.canonical_enrollment_path(root).display()
        );
    }

    if let Some(id) = id {
        let mut registry = servers::load(root)?;
        let was_default = registry.default.as_ref().is_some_and(|d| d.server == id);
        let had_name = registry.names.remove(&id).is_some();
        if was_default {
            registry.default = None;
        }
        if was_default || had_name {
            servers::save(root, &registry)?;
        }
        if was_default {
            println!(
                "It was the default; no default memory server is set now. Choose one with \
                 `fmem set default <id|name>`."
            );
        }
    }
    println!();
    // Said plainly, because the opposite is the reasonable assumption.
    println!("The device is STILL enrolled at the gateway. A device cannot");
    println!("un-enroll itself — revoke it from another device to do that.");
    Ok(())
}

/// Run `fmem auth`.
fn auth_command(root: &Path, command: &AuthCommand) -> Result<()> {
    match command {
        AuthCommand::Login { host, token } => {
            let origin = auth::origin(host)?;
            let token = match token {
                Some(token) => token.clone(),
                None => read_token_from_stdin()?,
            };
            auth::store(root, &origin, &token)?;
            println!("Stored a gateway credential for {origin}.");
            println!("  file   {}", auth::credentials_path(root).display());
            println!("  mode   0600 (owner only)");
            println!();
            println!("Now reach its memory servers:");
            println!("  fmem remote add {origin}");
            println!();
            println!("The credential is sent as `Authorization: Bearer ...` and is never");
            println!("printed. A browser sign-in (OIDC loopback + PKCE) is the follow-on;");
            println!("today this stores a token you already hold.");
            Ok(())
        }
    }
}

/// Read one line of token from stdin.
///
/// Preferred over `--token` when the token is in a pipe: an argument lands in
/// shell history and in `ps` output, and a credential on screen is a credential
/// disclosed.
fn read_token_from_stdin() -> Result<String> {
    use std::io::BufRead as _;
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("reading an access token from stdin")?;
    let token = line.trim().to_string();
    if token.is_empty() {
        anyhow::bail!("no access token was given: pass --token <t>, or pipe one on stdin");
    }
    Ok(token)
}

/// Run `fmem remote`.
async fn remote_command(root: &Path, command: &RemoteCommand) -> Result<()> {
    match command {
        RemoteCommand::Add { host, name } => {
            let url = remote::add(root, host, name.as_deref())?;
            discover_for_remote(root, &url).await
        }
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

    let registry = fmem_cli::servers::load(root)?;
    let inventory = fmem_cli::servers::inventory(root, &registry)?;
    let chosen = fmem_cli::servers::select(&inventory, selector)?;
    let fmem_cli::servers::Kind::Remote { url, .. } = &chosen.kind else {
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

/// List the memory servers a just-added remote's gateway exposes for the stored
/// credential.
///
/// No credential is not an error: the remote is recorded either way, and an
/// operator who has not authenticated is told how. A refusal from the gateway IS
/// an error — a 401 must never print as "no servers".
async fn discover_for_remote(root: &Path, url: &str) -> Result<()> {
    let origin = auth::origin(url)?;
    let Some(token) = auth::token_for(root, &origin)? else {
        println!();
        println!("No credential is stored for {origin}, so its memory servers were not queried.");
        println!("Authenticate with:  fmem auth login --host {origin}");
        return Ok(());
    };

    // Contacted BEFORE anything is printed, so a refusal cannot leave a header that
    // reads like a list that came back empty. A 401 propagates as an error and a
    // non-zero exit; a 403 is a different error, because it is a different problem.
    let servers = gateway::discover(&origin, &token).await?;

    println!();
    println!("Memory servers reachable on {origin}:");
    if servers.is_empty() {
        println!("  No memory servers are available on this account.");
        return Ok(());
    }
    let short_ids = memory_server_short_ids(&servers);
    for (server, short_id) in servers.iter().zip(short_ids) {
        let seen = server.last_seen_at.as_deref().unwrap_or("never seen");
        println!(
            "  {short_id:<32} {:<24} {}  last seen {seen}  {}",
            server.label, server.fingerprint, server.control_authorization
        );
    }
    println!();
    println!(
        "  Listed servers are discoverable; a control session is still authorized separately."
    );
    Ok(())
}

fn print_enrollment(record: &enrollment::EnrollmentRecord) {
    let e = &record.enrollment;
    println!("  device    {}", e.device_id);
    println!("  kind      {}", e.kind);
    println!("  label     {}", e.label);
    if let Some(email) = e.email.as_deref() {
        println!("  account   {email}");
    }
    println!("  console   {}", e.console_url);
    match (&record.gateway_url, record.gateway_source) {
        (Some(url), Some(source)) => println!("  gateway   {url} ({})", source.describe()),
        (Some(url), None) => println!("  gateway   {url}"),
        (None, _) => println!(
            "  gateway   NOT RECORDED — set it with `fmem set gateway {} <url>`",
            record.server_id()
        ),
    }
}

/// Load this system's key, creating one if it has none.
///
/// Uses `peer_cli`, so the file is the same shape `memory-sync p2p-keygen`
/// writes and `control-listen` reads — one key per system, usable by every
/// tool that needs it.
fn load_or_create_identity(
    path: &Path,
) -> Result<ferrosa_memory_core::remote_identity::InstanceSigningIdentity> {
    if path.exists() {
        return peer_cli::load_identity(path)
            .with_context(|| format!("reading {}", path.display()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let identity = peer_cli::keygen(path).with_context(|| format!("writing {}", path.display()))?;
    println!("new device key: {}", path.display());
    Ok(identity)
}

#[cfg(test)]
#[cfg(test)]
mod memory_server_tests {
    use super::{MemoryServer, memory_server_short_ids};

    fn server(device_id: &str) -> MemoryServer {
        MemoryServer {
            account_id: uuid::Uuid::nil(),
            device_id: uuid::Uuid::parse_str(device_id).unwrap(),
            fingerprint: String::new(),
            label: String::new(),
            last_seen_at: None,
            control_authorization: "discovery_only".to_owned(),
        }
    }

    #[test]
    fn short_ids_are_compact_and_expand_only_for_prefix_collisions() {
        let servers = [
            server("01234567-0000-0000-0000-000000000001"),
            server("01234567-0000-0000-0000-000000000002"),
            server("abcdef00-0000-0000-0000-000000000003"),
        ];

        assert_eq!(
            memory_server_short_ids(&servers),
            [
                "01234567000000000000000000000001",
                "01234567000000000000000000000002",
                "abcdef00",
            ]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The label must distinguish two systems on one host.
    #[test]
    fn the_default_label_differs_per_system() {
        let a = system::MemorySystem {
            port: 43971,
            config_path: None,
        };
        let b = system::MemorySystem {
            port: 43972,
            config_path: None,
        };
        assert_ne!(a.default_label("studio"), b.default_label("studio"));
    }

    /// `fmem` must parse the shapes the docs promise.
    #[test]
    fn the_documented_invocations_parse() {
        use clap::Parser;

        let cli = Cli::try_parse_from(["fmem", "login", "--system", "43971"]).expect("login");
        assert_eq!(cli.system, Some(43971));
        assert!(matches!(cli.command, Command::Login { .. }));

        let cli = Cli::try_parse_from([
            "fmem",
            "--console",
            "https://dev.fmem.ai",
            "login",
            "--label",
            "studio",
        ])
        .expect("console + label");
        assert_eq!(cli.console.as_deref(), Some("https://dev.fmem.ai"));

        assert!(Cli::try_parse_from(["fmem", "status"]).is_ok());
        assert!(Cli::try_parse_from(["fmem", "logout"]).is_ok());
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
                // Repeatable, in the order given: the ids are passed straight
                // back to the coordinator, so nothing here renames them.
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
        assert!(Cli::try_parse_from(["fmem", "set", "default", "x", "--tenant", "acme"]).is_ok());
        assert!(Cli::try_parse_from(["fmem", "set", "name", "local:43971", "Studio"]).is_ok());
        assert!(
            Cli::try_parse_from(["fmem", "set", "gateway", "c@1", "https://gw.example"]).is_ok()
        );
        assert!(Cli::try_parse_from(["fmem", "config", "get", "default"]).is_ok());
        assert!(
            Cli::try_parse_from(["fmem", "get", "9da2e2bd-cb01-51a3-96f3-32a06f03f048"]).is_ok()
        );
        let moved = Cli::try_parse_from(["fmem", "get", "default"])
            .expect_err("`fmem get default` moved to `fmem config get default`")
            .to_string();
        assert!(moved.contains("fmem config get default"), "{moved}");
        let cli = Cli::try_parse_from(["fmem", "login", "list"]).expect("login list");
        assert!(matches!(
            cli.command,
            Command::Login {
                action: Some(LoginAction::List),
                ..
            }
        ));
        let cli = Cli::try_parse_from(["fmem", "login"]).expect("bare login");
        assert!(matches!(cli.command, Command::Login { action: None, .. }));
        assert!(Cli::try_parse_from(["fmem", "login", "--gateway", "https://gw.example"]).is_ok());
    }

    /// A non-numeric port is refused by the parser rather than reaching
    /// resolution, so the error names the flag.
    #[test]
    fn a_bad_system_port_is_refused_at_parse_time() {
        use clap::Parser;
        assert!(Cli::try_parse_from(["fmem", "login", "--system", "not-a-port"]).is_err());
        assert!(Cli::try_parse_from(["fmem", "login", "--system", "99999"]).is_err());
    }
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

/// Where credentials come from: the process environment first, then the hook env file.
///
/// The hook file is read because it is where this suite already keeps these values
/// (`~/.config/ferrosa-memory/hooks/env`), and one convention beats two. It is parsed,
/// never sourced: a search command does not execute a credentials file.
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

/// Run `fmem share`.
async fn share_command(cli: &Cli) -> Result<()> {
    let Command::Share {
        query,
        recipient,
        expires,
        index,
        limit,
        revoke,
        yes,
        bm25,
        fts,
        vec,
        endpoint,
        json,
    } = &cli.command
    else {
        anyhow::bail!("share_command called for a different command");
    };

    let client = mcp::client_for_command(&settings::root(), endpoint.as_deref(), cli.system)?;

    // Revoking is its own action: the owner takes back a share they already made.
    if let Some(share_id) = revoke {
        let parsed = uuid::Uuid::parse_str(share_id.trim())
            .map_err(|_| anyhow::anyhow!("`{share_id}` is not a share id; it should be a UUID"))?;
        let outcome = client
            .call_tool(
                "note_share_revoke",
                serde_json::json!({ "share_id": parsed }),
            )
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if *json {
            println!(
                "{}",
                serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| outcome.to_string())
            );
        } else {
            println!("Revoked share {parsed}. Further reads of it are refused from now on.");
        }
        return Ok(());
    }

    let Some(query) = query.as_deref().filter(|q| !q.trim().is_empty()) else {
        anyhow::bail!("a query to share is required, or --revoke <share-id> to take a share back");
    };
    let Some(recipient) = recipient.as_deref() else {
        // Route through the same parser as a supplied id, so there is one message for
        // "no recipient" whether the flag was omitted or given empty.
        return Err(anyhow::anyhow!(
            share::parse_account_id("").err().unwrap_or_default()
        ));
    };
    let recipient =
        share::parse_account_id(recipient).map_err(|error| anyhow::anyhow!("{error}"))?;
    if let Some(raw) = expires {
        share::parse_expiry(raw).map_err(|error| anyhow::anyhow!("{error}"))?;
    }

    // Run the query the same way `fmem search` would, so what is shared is what was seen.
    let mut legs: Vec<&str> = Vec::new();
    for (on, flag) in [(bm25, "bm25"), (fts, "fts"), (vec, "vec")] {
        if *on {
            legs.push(flag);
        }
    }
    let selection = search::build_fusion_selection(&legs, &[], None)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let found = search::run_search(&client, query, share::MAX_RESULTS, &selection)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    // Narrow to one result when asked, before the plan is built, so the preview shows
    // exactly what will be sent.
    let found = match index {
        Some(position) => share::share_from_results(&found, *position)
            .map_err(|error| anyhow::anyhow!("{error}"))?,
        None => found,
    };

    let plan = share::plan_share(query, &found, recipient, expires.as_deref(), *limit)
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    if !*yes {
        // The default is a preview. Sharing sends data to another account, and an
        // operator should see what leaves before it leaves.
        print!("{}", share::render_preview(&plan, query));
        return Ok(());
    }

    let outcome = client
        .call_tool("note_share_create", plan.request())
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    if *json {
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| outcome.to_string())
        );
        return Ok(());
    }

    let share_id = outcome
        .get("share_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("(the server did not return an id)");
    println!(
        "Shared {} result(s) from \"{query}\" with {recipient}.",
        plan.included_results
    );
    if plan.truncated {
        println!(
            "  {} more matched this query and were NOT included.",
            plan.dropped_results
        );
    }
    println!("  expires    : {}", plan.expires_at.to_rfc3339());
    println!("  share id   : {share_id}");
    println!();
    println!("Revoke it any time with: fmem share --revoke {share_id}");
    Ok(())
}

/// Run `fmem pack`.
async fn pack_command(command: &PackCommand) -> Result<()> {
    match command {
        PackCommand::Keygen { out, no_clobber } => {
            let path = out.clone().unwrap_or_else(pack::default_key_path);
            if *no_clobber && path.exists() {
                anyhow::bail!(
                    "{} already exists; refusing to overwrite a key that packs may be \
                     sealed under",
                    path.display()
                );
            }
            pack::PackKey::generate_to_file(&path).map_err(|error| anyhow::anyhow!("{error}"))?;
            println!("Wrote a pack key to {}.", path.display());
            println!("Keep it: a pack sealed under it cannot be opened without it.");
            Ok(())
        }

        PackCommand::New {
            query,
            scope_tags,
            max_rows,
            max_derivation_cost,
            outputs,
            expires,
            recipient,
            key_file,
            namespace,
            out,
        } => {
            let expires_at =
                share::parse_expiry(expires).map_err(|error| anyhow::anyhow!("{error}"))?;
            if scope_tags.is_empty() {
                anyhow::bail!(
                    "a locked query set needs a scope: pass --scope-tag. Without one it would \
                     read the whole graph rather than a chosen part of it."
                );
            }
            let locked = pack::LockedQuerySet {
                canonical_query: query.clone(),
                scope_tags: scope_tags.clone(),
                max_rows: *max_rows,
                // A default derived from the row bound keeps the two in step: a bigger row
                // bound implies more work, so an operator who sets one gets the other sized
                // to match unless they say otherwise.
                max_derivation_cost: max_derivation_cost.unwrap_or(max_rows.saturating_mul(200)),
                output_fields: if outputs.is_empty() {
                    vec!["result".to_owned()]
                } else {
                    outputs.clone()
                },
                expires_at,
            };
            // Refused here rather than at the server, so an unbounded set never leaves.
            locked
                .validate()
                .map_err(|error| anyhow::anyhow!("{error}"))?;

            let key =
                pack::PackKey::from_file(key_file).map_err(|error| anyhow::anyhow!("{error}"))?;
            let recipient =
                pack::parse_fingerprint(recipient).map_err(|error| anyhow::anyhow!("{error}"))?;

            // The teacher is this host. Without a device identity the pack is still sealed,
            // but the provenance says so rather than inventing one.
            let teacher = pack::local_teacher_fingerprint();
            let provenance = ferrosa_memory_p2p::pack::PackProvenanceEnvelope {
                teacher_instance_id: ferrosa_memory_core::remote_identity::InstanceId::new(),
                teacher_fingerprint: teacher,
                learner_fingerprint: recipient,
                request_id: None,
                source_namespace: namespace.clone(),
            };

            let sealed = pack::seal(&locked, &key, &provenance, pack::DEFAULT_SUITE)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            pack::write_pack(out, &sealed).map_err(|error| anyhow::anyhow!("{error}"))?;

            println!("Sealed a locked query set into {}.", out.display());
            println!();
            print!("{}", pack::render_locked(&locked));
            println!();
            println!("Sealed for  : {}", provenance.learner_fingerprint.0);
            println!("Ciphertext  : {} bytes", sealed.pack_ref().ciphertext_len());
            println!();
            println!("Write it with `fmem pack info {}`.", out.display());
            Ok(())
        }

        PackCommand::Info { pack: path, json } => {
            let sealed = pack::read_pack(path).map_err(|error| anyhow::anyhow!("{error}"))?;
            if *json {
                let manifest = serde_json::to_value(&sealed.pack_ref().manifest)
                    .unwrap_or_else(|_| serde_json::json!({}));
                println!(
                    "{}",
                    serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| "{}".to_owned())
                );
            } else {
                print!("{}", pack::render_info(&sealed));
            }
            Ok(())
        }

        PackCommand::Open {
            pack: path,
            key_file,
            reader,
        } => {
            let sealed = pack::read_pack(path).map_err(|error| anyhow::anyhow!("{error}"))?;
            let key =
                pack::PackKey::from_file(key_file).map_err(|error| anyhow::anyhow!("{error}"))?;
            let reader =
                pack::parse_fingerprint(reader).map_err(|error| anyhow::anyhow!("{error}"))?;
            let opened =
                pack::open(&sealed, &key, &reader).map_err(|error| anyhow::anyhow!("{error}"))?;
            println!("Opened {}.", path.display());
            println!();
            print!("{}", pack::render_locked(opened.locked_query_set()));
            Ok(())
        }

        PackCommand::Verify {
            pack: path,
            key_file,
            reader,
        } => {
            let sealed = pack::read_pack(path).map_err(|error| anyhow::anyhow!("{error}"))?;
            let key =
                pack::PackKey::from_file(key_file).map_err(|error| anyhow::anyhow!("{error}"))?;
            let reader =
                pack::parse_fingerprint(reader).map_err(|error| anyhow::anyhow!("{error}"))?;
            let opened =
                pack::open(&sealed, &key, &reader).map_err(|error| anyhow::anyhow!("{error}"))?;
            let manifest = &opened.pack_ref().manifest;
            println!(
                "OK: {} opens and its contents are intact ({} chunk(s), {} bytes of ciphertext).",
                path.display(),
                manifest.chunk_macs.len(),
                opened.pack_ref().ciphertext_len()
            );
            Ok(())
        }
    }
}
