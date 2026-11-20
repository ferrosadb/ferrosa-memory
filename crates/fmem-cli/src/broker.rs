//! `fmem broker`: who may offer capabilities to this machine's memory, and
//! which harnesses may call them.
//!
//! Edits `<FERROSA_HOME>/config/broker.toml` through
//! `ferrosa_memory_broker::policy_file`, the same rules the broker loads with:
//! locked, validated, written atomically 0600. A provider never enrols
//! itself; this command is how an operator (or an installer acting for one)
//! does. Keys go in as PUBLIC keys only, from a file or stdin, never on the
//! command line, and are never printed back except as the public key the
//! policy already holds.
//!
//! ```text
//! <provider> print-public-key | fmem broker allow listener --key - --offer observe
//! fmem broker grant observe                 # every local harness
//! fmem broker grant operate --harness codex # one harness additionally
//! fmem broker list
//! fmem broker revoke listener
//! ```
//!
//! Correctness: Correct when every write is one the broker accepts, a refused
//! edit leaves the file untouched, and no input key is ever echoed.
//! Last revised: 2026-11-19
//! Last changed: Created (t_b2600d6e).

use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use ferrosa_memory_broker::Grant;
use ferrosa_memory_broker::policy::PolicyDocument;
use ferrosa_memory_broker::policy_file::{self, Change, Edit};

/// `fmem broker <command>`.
#[derive(Debug, clap::Subcommand)]
pub enum BrokerCommand {
    /// Enrol a provider: it may register under this id with this public key,
    /// offering capabilities that require these grants.
    Allow {
        /// The provider id, e.g. `listener` (its socket's name).
        provider: String,
        /// A file holding the provider's PUBLIC key (base64url), or `-` for
        /// stdin. Never the key itself on the command line.
        #[arg(long)]
        key: PathBuf,
        /// Grants its capabilities may require: observe, operate. Repeatable.
        #[arg(long = "offer", value_parser = parse_grant, default_value = "observe")]
        offers: Vec<Grant>,
    },
    /// Remove a provider's enrolment. Memory refuses its next call.
    Revoke {
        /// The provider id.
        provider: String,
    },
    /// Let every local harness, or one, call capabilities requiring a grant.
    Grant {
        /// observe or operate.
        #[arg(value_parser = parse_grant)]
        grant: Grant,
        /// Only this harness (its FERROSA_MEMORY_HARNESS_ID).
        #[arg(long)]
        harness: Option<String>,
    },
    /// Withdraw a grant from every local harness, or from one.
    Ungrant {
        /// observe or operate.
        #[arg(value_parser = parse_grant)]
        grant: Grant,
        /// Only this harness.
        #[arg(long)]
        harness: Option<String>,
    },
    /// Show enrolled providers and caller grants.
    List,
}

fn parse_grant(word: &str) -> Result<Grant, String> {
    Grant::parse(word).ok_or_else(|| format!("{word:?} is not a grant (observe, operate)"))
}

/// The policy file under the Ferrosa root.
#[must_use]
pub fn policy_path(root: &Path) -> PathBuf {
    ferrosa_memory_broker::socket::policy_path(root)
}

/// Run one `fmem broker` command against `root`, reading a `-` key from
/// `stdin`.
pub fn run(root: &Path, command: &BrokerCommand, stdin: &mut dyn std::io::Read) -> Result<()> {
    let path = policy_path(root);
    let uid = ferrosa_memory_broker::socket::effective_uid();
    match command {
        BrokerCommand::Allow {
            provider,
            key,
            offers,
        } => {
            let key = read_public_key(key, stdin)?;
            let done = policy_file::edit(&path, uid, |doc| {
                policy_file::allow(doc, provider, &key, offers)
            })?;
            report(&path, done, &format!("provider {provider} is enrolled"));
            let (doc, _) = policy_file::read(&path, uid)?;
            if doc.callers.local.is_empty() && doc.callers.harness.is_empty() {
                println!(
                    "No harness holds any grant yet, so its tools are listed to none. \
                     Grant one with: fmem broker grant observe"
                );
            }
        }
        BrokerCommand::Revoke { provider } => {
            let done = policy_file::edit(&path, uid, |doc| policy_file::revoke(doc, provider))?;
            report(
                &path,
                done,
                &format!("provider {provider} is revoked; memory refuses its next call"),
            );
        }
        BrokerCommand::Grant { grant, harness } => {
            let done = policy_file::edit(&path, uid, |doc| {
                Ok(policy_file::grant(doc, *grant, harness.as_deref()))
            })?;
            report(
                &path,
                done,
                &format!("{} holds `{}`", who(harness.as_deref()), grant.as_str()),
            );
        }
        BrokerCommand::Ungrant { grant, harness } => {
            let done = policy_file::edit(&path, uid, |doc| {
                Ok(policy_file::ungrant(doc, *grant, harness.as_deref()))
            })?;
            report(
                &path,
                done,
                &format!(
                    "{} no longer holds `{}`",
                    who(harness.as_deref()),
                    grant.as_str()
                ),
            );
        }
        BrokerCommand::List => {
            let (doc, _) = policy_file::read(&path, uid)?;
            print!("{}", render(&path, &doc));
        }
    }
    Ok(())
}

fn who(harness: Option<&str>) -> String {
    harness.map_or_else(
        || "every local harness".to_owned(),
        |id| format!("harness {id}"),
    )
}

/// A public key from a file or stdin. Bounded: a public key is one short line.
fn read_public_key(source: &Path, stdin: &mut dyn std::io::Read) -> Result<String> {
    const MAX_KEY_FILE_BYTES: u64 = 4096;
    let mut bytes = Vec::new();
    if source == Path::new("-") {
        stdin
            .take(MAX_KEY_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("reading the public key from stdin")?;
    } else {
        std::fs::File::open(source)
            .with_context(|| format!("opening {}", source.display()))?
            .take(MAX_KEY_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("reading {}", source.display()))?;
    }
    if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
        bail!("the key input is larger than a public key could be");
    }
    Ok(policy_file::parse_public_key(&bytes)?)
}

fn report(path: &Path, done: Edit, what: &str) {
    match done.change {
        Change::Changed => println!("{what} ({}).", path.display()),
        Change::Unchanged => println!("{what} already; {} is unchanged.", path.display()),
    }
    if done.dropped_comments {
        eprintln!(
            "note: {} had # comments, which this rewrite does not keep",
            path.display()
        );
    }
}

/// `fmem broker list` output.
#[must_use]
pub fn render(path: &Path, doc: &PolicyDocument) -> String {
    let mut out = format!("Broker policy: {}\n\nProviders:\n", path.display());
    if doc.provider.is_empty() {
        out.push_str("  none enrolled\n");
    }
    for entry in &doc.provider {
        out.push_str(&format!(
            "  {:<12} offers {:<16} key {}\n",
            entry.id,
            entry.may_offer.join(","),
            entry.public_key
        ));
    }
    out.push_str("\nCallers:\n");
    out.push_str(&format!(
        "  every local harness: {}\n",
        grants_or_none(&doc.callers.local)
    ));
    for (id, entry) in &doc.callers.harness {
        out.push_str(&format!(
            "  harness {id}: {}\n",
            grants_or_none(&entry.grants)
        ));
    }
    out
}

fn grants_or_none(grants: &[String]) -> String {
    if grants.is_empty() {
        "no grants".to_owned()
    } else {
        grants.join(", ")
    }
}
