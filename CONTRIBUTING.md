# Contributing to Ferrosa Memory

Thanks for your interest. Ferrosa Memory is the structured memory backend for
LLM agents, exposed over the Model Context Protocol (MCP). It builds on
[Ferrosa](https://github.com/ferrosadb/ferrosa) for storage and query.

We welcome contributions of all sizes — bug reports, documentation,
performance improvements, new tools, and additional MCP transports.

Our tests do not run the commands on this page.

## Code of Conduct

This project follows the [Contributor Covenant 2.1](CODE_OF_CONDUCT.md).
Participation is conditioned on adherence to its terms.

## Getting Started

### Prerequisites

- macOS or Linux
- [rustup](https://rustup.rs), which installs the toolchain that `rust-toolchain.toml` names
- A C compiler, `cmake` and `perl`, because some dependencies are compiled from C
- To use the server or run the tests that need a database: a Ferrosa database. The
  [first tutorial](docs/tutorials/getting-started/getting-started.adoc) installs one.

### Building

```bash
git clone https://github.com/ferrosadb/ferrosa-memory.git
cd ferrosa-memory
cargo build --release -p ferrosa-memory-mcp -p fmem-cli
target/release/fmem --version
```

To try your build with an agent, [install a release](README.md#install) first. Then put the
path of `target/release/ferrosa-memory-mcp` in the settings of the agent. The configuration
file can stay the same.

### Running the Test Suite

```bash
cargo nextest run --workspace --all-features   # All crates, default profile
cargo nextest run -p ferrosa-memory-core
```

Tests run through [cargo-nextest](https://nexte.st). A test that needs
something the default run cannot provide lives in a module named for the
requirement: `needs_cluster`, `needs_auth_node`, `needs_loopback_net`,
`needs_db_restart`, `needs_embed_server`, or `slow`. The default profile in `.config/nextest.toml` leaves those out; each
has a profile of the same name that runs exactly its tests:

```bash
export $(scripts/start-test-cluster.sh --env)
cargo nextest run --workspace --all-features --profile needs_cluster
```

Run without its requirement, such a test FAILS naming the missing variable; it
never skips. There is no `#[ignore]` in this workspace; please keep it that
way. Plain `cargo test` ignores nextest profiles, so it runs the marked tests
too and they fail on a machine without their requirement.

CI (`.github/workflows/ci.yml`) runs the default and `needs_loopback_net`
profiles on Linux and macOS. The other profiles need a Ferrosa cluster or
another service, so run the ones your change touches locally and say so in the
pull request.

### Hygiene Checklist (Before Every Commit)

The same checks CI runs:

1. `cargo fmt --all --check` — format
2. `cargo clippy --workspace --all-targets --all-features -- -D warnings` — lint, zero warnings
3. `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --document-private-items` — docs build clean
4. `cargo nextest run --workspace --all-features` and
   `cargo nextest run --workspace --all-features --profile needs_loopback_net` — tests pass
5. `cargo deny --all-features check advisories bans licenses sources` — dependency policy

[`model-servers/`](model-servers/README.md) is a separate workspace. When you
change it, run the same checks from inside it. The `model-servers` job in
`.github/workflows/ci.yml` lists the commands.

### Tutorials and the README

`docs/tutorials/` holds one folder for each guide. A page contains no command of its own: it
includes the commands from `steps.sh` and the output from `expected/`. The CI job `tutorials`
installs this repository's build on a clean machine, runs every command and compares the
output. [`scripts/docs/README.md`](scripts/docs/README.md) describes the format.

After a change to a page, to `README.md` or to something they show:

```bash
docs=(--docs docs --docs plugin --docs CONTRIBUTING.md)
python3 scripts/docs/doc_blocks.py lock docs/tutorials "${docs[@]}"
python3 scripts/docs/doc_blocks.py check docs/tutorials --readme README.md "${docs[@]}"
```

To run the pages yourself, use a virtual machine that you can throw away. They install
services and use the standard ports. `scripts/docs-support/prepare-checkout.sh` packs your
build for them.

Two tables are made from the program: the list of tools in `using-memory` and the list of
settings in `configuration`. If you add a tool or a setting, add its description to
`tool-descriptions.txt` or `settings.txt` in the folder of the page, and run `generate.py`
there. The run fails when one is missing.

## Development Workflow

### Branching

- Fork the repository and create a topic branch off `main`
- Branch naming: `feat/short-description`, `fix/issue-summary`, `docs/what-changed`
- Never commit directly to `main`

### Commit Messages

Conventional-commit style:

- `feat(crate): summary` — new feature
- `fix(crate): summary` — bug fix
- `refactor(crate): summary` — restructure without behavior change
- `test(crate): summary` — test-only change
- `docs: summary` — documentation
- `chore: summary` — tooling, deps, build

Body explains *why*. The diff already shows the *what*.

### Test-Driven Development

For new tools and bug fixes, write the failing test first, then make it pass,
then refactor. For bug fixes specifically: include a regression test.

### Pull Requests

- Keep PRs focused. One bug fix or one feature per PR.
- Include test coverage. PRs without tests for new behavior will be requested
  to add them.
- Link the issue number if one exists: "Closes #123".
- Mark drafts as drafts. Mark ready-for-review when CI is green.

PRs are squash-merged by default.

## Versioning

**Your PR does not bump the version.** Maintainers set
`[workspace.package].version` in `Cargo.toml` when they cut a release.

- **The PR title must be a Conventional Commit** (`type(scope): summary`). PRs
  are squash-merged, so the title is what `main` records, and it says what
  kind of bump the change calls for: breaking (`type!:` or a `BREAKING
  CHANGE:` footer) -> major (minor while the major is 0), `feat` -> minor,
  anything else -> patch.

### Cutting a release

1. Merge a pull request that sets `[workspace.package].version` and updates
   `Cargo.lock` (`cargo update --workspace`).
2. When CI has passed on `main`, open **Actions > Release > Run workflow** and
   run it on `main`.

The workflow builds and install-tests every target, creates the tag
`v<version>`, publishes the release and installs it again from the published
files. It stops before building if the version was already released or if CI has
not passed on that commit. A version with a hyphen, such as `1.2.3-rc.1`,
becomes a prerelease, and the installer does not pick it up as the latest.

## Areas Where Help Is Welcome

- **MCP transport coverage** — additional client compatibility (Claude Desktop,
  Claude Code, third-party agents)
- **Memory-tool ergonomics** — better error messages, smarter argument parsing
- **Performance** — profiling, batch tooling, indexing improvements
- **Documentation** — examples, integration guides, agent-trajectory case studies
- **Test coverage** — property tests, fuzz inputs, agent-trajectory replay

## What We Don't Accept

- Code generated by AI tools without human review and understanding. Using AI
  as an assistant is fine; the contributor must understand and stand behind
  every line they submit.
- Drive-by formatting changes that touch unrelated files.
- Dependency bumps without a stated reason.
- Changes that disable or skip existing tests without replacing them.

## Reporting Bugs

Open a [GitHub issue](https://github.com/ferrosadb/ferrosa-memory/issues) with:

- Ferrosa Memory version (commit hash or release tag)
- MCP client and transport (e.g. Claude Desktop / stdio)
- Reproduction steps, ideally a minimal self-contained example
- Expected vs actual behavior
- Relevant logs (sanitize secrets first)
- Environment: OS, Rust version, Ferrosa version

Security issues — please do **not** open a public issue. See [SECURITY.md](SECURITY.md).

## License

By contributing, you agree that your contributions will be licensed under the
Apache License, Version 2.0. See [LICENSE](LICENSE).
