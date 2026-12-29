//! Module: the coding agents `fmem` can connect to memory, and their config files.
//!
//! One table, [`AGENTS`], says where each agent keeps its MCP servers, hooks and
//! skills. `fmem doctor` reads through it and `fmem harness setup` writes through
//! it, so the two cannot disagree about where an entry belongs. An agent that is
//! not in the table still works with memory; its entry is added by hand.
//!
//! Correctness: Correct when an entry the agent would use is found wherever the
//! agent looks for it, a write changes only the `ferrosa-memory` entry and keeps a
//! copy of the file it replaced, and a file that cannot be parsed is reported and
//! never rewritten.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The MCP server name every entry uses.
pub const ENTRY_KEY: &str = "ferrosa-memory";

/// The variable that names the server's config file.
pub const CONFIG_VARIABLE: &str = "FERROSA_MEMORY_CONFIG";

/// The memory server's file name.
const SERVER: &str = "ferrosa-memory-mcp";

/// How an agent stores its MCP servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    /// Claude Code: `mcpServers` in JSON, for the user, a folder, or a project.
    ClaudeJson,
    /// Codex: `[mcp_servers.<name>]` tables in TOML.
    CodexToml,
}

/// One agent, with its paths relative to the home directory.
#[derive(Debug)]
pub struct Agent {
    /// What `--harness` takes.
    pub id: &'static str,
    /// What to call it on screen.
    pub name: &'static str,
    /// Any of these existing means the agent is used here.
    markers: &'static [&'static str],
    config: &'static str,
    format: Format,
    hooks: &'static str,
    skills: &'static str,
}

/// Every agent `fmem` knows how to check and connect.
pub const AGENTS: [Agent; 2] = [
    Agent {
        id: "claude-code",
        name: "Claude Code",
        markers: &[".claude", ".claude.json"],
        config: ".claude.json",
        format: Format::ClaudeJson,
        hooks: ".claude/settings.json",
        skills: ".claude/skills",
    },
    Agent {
        id: "codex",
        name: "Codex",
        markers: &[".codex"],
        config: ".codex/config.toml",
        format: Format::CodexToml,
        hooks: ".codex/hooks.json",
        skills: ".codex/skills",
    },
];

/// The agents to act on: the named ones, or every one used under `home`.
///
/// # Errors
///
/// A name is not in [`AGENTS`].
pub fn select(home: &Path, ids: &[String]) -> Result<Vec<&'static Agent>, String> {
    if ids.is_empty() {
        return Ok(AGENTS
            .iter()
            .filter(|agent| agent.markers.iter().any(|m| home.join(m).exists()))
            .collect());
    }
    let mut found: Vec<&'static Agent> = Vec::new();
    for id in ids {
        let agent = AGENTS.iter().find(|agent| agent.id == id).ok_or_else(|| {
            let known: Vec<&str> = AGENTS.iter().map(|agent| agent.id).collect();
            format!(
                "fmem does not know the agent {id:?}; it knows {}. Any other MCP client works \
                 too: add a server that runs {SERVER} with {CONFIG_VARIABLE} set",
                known.join(" and ")
            )
        })?;
        if !found.iter().any(|seen| seen.id == agent.id) {
            found.push(agent);
        }
    }
    Ok(found)
}

/// How to start the memory server.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl Launch {
    /// The server installed beside this `fmem`, with the config it would use.
    ///
    /// # Errors
    ///
    /// There is no server beside `fmem`, or no config file to give it.
    pub fn installed() -> Result<Self, String> {
        let exe = std::env::current_exe()
            .map_err(|error| format!("cannot tell where fmem is installed: {error}"))?;
        // As invoked first: a package manager's stable link outlives the
        // versioned directory it resolves to.
        let resolved = std::fs::canonicalize(&exe)
            .map_err(|error| format!("cannot resolve {}: {error}", exe.display()))?;
        let program = [&exe, &resolved]
            .into_iter()
            .map(|exe| exe.with_file_name(SERVER))
            .find(|program| program.is_file())
            .ok_or_else(|| {
                format!(
                    "{SERVER} is not installed beside {}; install both from one release",
                    exe.display()
                )
            })?;
        let config =
            ferrosa_memory_core::config::locate_config_path().map_err(|error| error.to_string())?;
        let config = std::path::absolute(&config)
            .map_err(|error| format!("cannot resolve {}: {error}", config.display()))?;
        Ok(Self {
            program,
            args: Vec::new(),
            env: BTreeMap::from([(CONFIG_VARIABLE.to_owned(), config.display().to_string())]),
        })
    }
}

/// How an entry reaches the memory server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The agent starts the server itself.
    Start(Launch),
    /// The agent calls a server that is already running.
    Call(String),
}

/// What an agent's configuration says about memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// No `ferrosa-memory` server anywhere the agent looks.
    Missing {
        /// The file `fmem harness setup` would add it to.
        file: PathBuf,
    },
    /// The entry the agent would use.
    Found { file: PathBuf, target: Target },
    /// A file that cannot be read, so nothing is known.
    Unreadable { file: PathBuf, why: String },
}

impl Agent {
    /// The user-wide config file `fmem harness setup` writes.
    #[must_use]
    pub fn config_file(&self, home: &Path) -> PathBuf {
        home.join(self.config)
    }

    /// The file its lifecycle hooks are registered in.
    #[must_use]
    pub fn hooks_file(&self, home: &Path) -> PathBuf {
        home.join(self.hooks)
    }

    /// The directory its skills are copied into.
    #[must_use]
    pub fn skills_dir(&self, home: &Path) -> PathBuf {
        home.join(self.skills)
    }

    /// The entry this agent would use when it is started in `folder`.
    #[must_use]
    pub fn entry(&self, home: &Path, folder: &Path) -> Entry {
        let file = self.config_file(home);
        match self.find_entry(&file, folder) {
            Ok(None) => Entry::Missing { file },
            Ok(Some((file, entry))) => match target_of(&entry) {
                Some(target) => Entry::Found { file, target },
                None => Entry::Unreadable {
                    file,
                    why: format!("the `{ENTRY_KEY}` entry has neither a `command` nor a `url`"),
                },
            },
            Err((file, why)) => Entry::Unreadable { file, why },
        }
    }

    /// The raw entry and the file it came from, nearest scope first.
    fn find_entry(
        &self,
        user_file: &Path,
        folder: &Path,
    ) -> Result<Option<(PathBuf, Value)>, (PathBuf, String)> {
        let user = self
            .read(user_file)
            .map_err(|why| (user_file.to_path_buf(), why))?;
        let pick = |servers: Option<&Value>| servers.and_then(|s| s.get(ENTRY_KEY)).cloned();
        if self.format == Format::CodexToml {
            return Ok(pick(user.get("mcp_servers")).map(|e| (user_file.to_path_buf(), e)));
        }
        // Claude Code uses a folder's private servers before the project's
        // shared ones, and those before the user's.
        for dir in folder.ancestors() {
            let private = user
                .get("projects")
                .and_then(|projects| projects.get(dir.to_string_lossy().as_ref()))
                .and_then(|project| project.get("mcpServers"));
            if let Some(entry) = pick(private) {
                return Ok(Some((user_file.to_path_buf(), entry)));
            }
        }
        for dir in folder.ancestors() {
            let file = dir.join(".mcp.json");
            let shared = self.read(&file).map_err(|why| (file.clone(), why))?;
            if let Some(entry) = pick(shared.get("mcpServers")) {
                return Ok(Some((file, entry)));
            }
        }
        Ok(pick(user.get("mcpServers")).map(|e| (user_file.to_path_buf(), e)))
    }

    /// The file as JSON; an absent or empty file is an empty object.
    fn read(&self, file: &Path) -> Result<Value, String> {
        let text = read_or_empty(file)?;
        if text.trim().is_empty() {
            return Ok(Value::Object(serde_json::Map::new()));
        }
        match self.format {
            Format::ClaudeJson => {
                serde_json::from_str(&text).map_err(|error| format!("not valid JSON: {error}"))
            }
            Format::CodexToml => {
                toml::from_str(&text).map_err(|error| format!("not valid TOML: {error}"))
            }
        }
    }

    /// Point this agent's user-wide entry at `launch`.
    ///
    /// Everything else in the file is kept. The file it replaces is copied
    /// beside it first; the copy's path is returned when there was one.
    ///
    /// # Errors
    ///
    /// The file cannot be parsed, has something else where the servers belong,
    /// changed while it was being edited, or cannot be written.
    pub fn connect(&self, home: &Path, launch: &Launch) -> Result<Option<PathBuf>, String> {
        let file = self.config_file(home);
        let before = read_or_empty(&file)?;
        let after = match self.format {
            Format::ClaudeJson => edit_json(&before, launch),
            Format::CodexToml => edit_toml(&before, launch),
        }
        .map_err(|why| format!("{} was not changed: {why}", file.display()))?;
        replace(&file, &before, &after)
    }
}

/// How an entry reaches the server, in any shape the agents accept.
fn target_of(entry: &Value) -> Option<Target> {
    if let Some(url) = entry.get("url").and_then(Value::as_str) {
        return Some(Target::Call(url.to_owned()));
    }
    let program = PathBuf::from(entry.get("command")?.as_str()?);
    let args = entry.get("args").and_then(Value::as_array);
    let env = entry.get("env").and_then(Value::as_object);
    Some(Target::Start(Launch {
        program,
        args: args
            .into_iter()
            .flatten()
            .filter_map(|arg| arg.as_str().map(str::to_owned))
            .collect(),
        env: env
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
            .collect(),
    }))
}

fn edit_json(before: &str, launch: &Launch) -> Result<String, String> {
    let mut root: Value = if before.trim().is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        serde_json::from_str(before).map_err(|error| format!("not valid JSON: {error}"))?
    };
    root.as_object_mut()
        .ok_or("its top level is not an object")?
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or("its `mcpServers` is not an object")?
        .insert(
            ENTRY_KEY.to_owned(),
            serde_json::json!({
                "type": "stdio",
                "command": launch.program,
                "args": launch.args,
                "env": launch.env,
            }),
        );
    let mut text = serde_json::to_string_pretty(&root).map_err(|error| error.to_string())?;
    text.push('\n');
    Ok(text)
}

/// Edited in place, so comments and layout survive.
fn edit_toml(before: &str, launch: &Launch) -> Result<String, String> {
    use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, value};
    let mut document: DocumentMut = before
        .parse()
        .map_err(|error| format!("not valid TOML: {error}"))?;
    let mut entry = Table::new();
    entry.insert("command", value(launch.program.display().to_string()));
    if !launch.args.is_empty() {
        entry.insert("args", value(launch.args.iter().collect::<Array>()));
    }
    entry.insert("env", value(launch.env.iter().collect::<InlineTable>()));
    let servers = document.entry("mcp_servers").or_insert_with(|| {
        let mut servers = Table::new();
        servers.set_implicit(true);
        Item::Table(servers)
    });
    servers
        .as_table_mut()
        .ok_or("its `mcp_servers` is not a table")?
        .insert(ENTRY_KEY, Item::Table(entry));
    Ok(document.to_string())
}

fn read_or_empty(file: &Path) -> Result<String, String> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("cannot read {}: {error}", file.display())),
    }
}

/// Swap `after` in for `before`, keeping a copy of what was there.
fn replace(file: &Path, before: &str, after: &str) -> Result<Option<PathBuf>, String> {
    let failed = |what: &str, error: std::io::Error| {
        format!("cannot {what} for {}: {error}", file.display())
    };
    // A dotfile manager's link stays a link: the file it names is replaced.
    let target = match std::fs::canonicalize(file) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => file.to_path_buf(),
        Err(error) => return Err(failed("resolve the path", error)),
    };
    let dir = target.parent().ok_or("the config file has no directory")?;
    std::fs::create_dir_all(dir).map_err(|error| failed("create the directory", error))?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)
        .map_err(|error| failed("stage the new file", error))?;
    staged
        .write_all(after.as_bytes())
        .and_then(|()| staged.as_file().sync_all())
        .map_err(|error| failed("write the new file", error))?;
    if !target.exists() {
        // Refuses to replace a file the agent created in the meantime.
        staged
            .persist_noclobber(&target)
            .map_err(|error| failed("save the new file", error.error))?;
        return Ok(None);
    }
    let permissions = std::fs::metadata(&target)
        .map_err(|error| failed("read the permissions", error))?
        .permissions();
    staged
        .as_file()
        .set_permissions(permissions)
        .map_err(|error| failed("keep the permissions", error))?;
    let stamp = jiff::Timestamp::now().as_millisecond();
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".before-fmem-{stamp}"));
    let copy = target.with_file_name(name);
    std::fs::copy(&target, &copy).map_err(|error| failed("keep a copy", error))?;
    if read_or_empty(&target)? != before {
        return Err(format!(
            "{} changed while fmem was editing it, so it was left alone; close the agent and \
             run this again",
            file.display()
        ));
    }
    staged
        .persist(&target)
        .map_err(|error| failed("save the new file", error.error))?;
    Ok(Some(copy))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch() -> Launch {
        Launch {
            program: PathBuf::from("/opt/fmem/bin/ferrosa-memory-mcp"),
            args: Vec::new(),
            env: BTreeMap::from([(CONFIG_VARIABLE.to_owned(), "/opt/fmem/c.toml".to_owned())]),
        }
    }

    fn agent(id: &str) -> &'static Agent {
        AGENTS.iter().find(|agent| agent.id == id).unwrap()
    }

    fn found(entry: Entry) -> Target {
        match entry {
            Entry::Found { target, .. } => target,
            other => panic!("expected an entry, got {other:?}"),
        }
    }

    #[test]
    fn only_agents_used_here_are_selected_unless_one_is_named() {
        let home = tempfile::tempdir().unwrap();
        assert!(select(home.path(), &[]).unwrap().is_empty());
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        let ids = |agents: Vec<&Agent>| agents.iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids(select(home.path(), &[]).unwrap()), ["codex"]);
        let named = ["claude-code".to_owned(), "claude-code".to_owned()];
        assert_eq!(ids(select(home.path(), &named).unwrap()), ["claude-code"]);
        let error = select(home.path(), &["emacs".to_owned()]).unwrap_err();
        assert!(error.contains("claude-code and codex"), "{error}");
    }

    #[test]
    fn connecting_each_agent_writes_an_entry_it_reads_back() {
        for agent in &AGENTS {
            let home = tempfile::tempdir().unwrap();
            assert!(matches!(
                agent.entry(home.path(), home.path()),
                Entry::Missing { .. }
            ));
            assert_eq!(agent.connect(home.path(), &launch()).unwrap(), None);
            let target = found(agent.entry(home.path(), home.path()));
            assert_eq!(target, Target::Start(launch()), "{}", agent.id);
        }
    }

    #[test]
    fn codex_comments_and_other_servers_survive() {
        let home = tempfile::tempdir().unwrap();
        let codex = agent("codex");
        let file = codex.config_file(home.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let before = "# mine\nmodel = \"m\" # keep\n\n[mcp_servers.other]\ncommand = \"o\"\n";
        std::fs::write(&file, before).unwrap();
        let copy = codex.connect(home.path(), &launch()).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(copy).unwrap(), before);
        let after = std::fs::read_to_string(&file).unwrap();
        assert!(after.starts_with(before), "{after}");
        assert!(after.contains("[mcp_servers.ferrosa-memory]"), "{after}");
    }

    #[test]
    fn claude_settings_and_other_servers_survive() {
        let home = tempfile::tempdir().unwrap();
        let claude = agent("claude-code");
        let file = claude.config_file(home.path());
        std::fs::write(
            &file,
            r#"{"numStartups": 7, "mcpServers": {"other": {"command": "o"}}}"#,
        )
        .unwrap();
        claude.connect(home.path(), &launch()).unwrap();
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(after["numStartups"], 7);
        assert_eq!(after["mcpServers"]["other"]["command"], "o");
    }

    #[test]
    fn a_file_that_does_not_parse_is_reported_and_left_alone() {
        for (agent, text) in [(agent("claude-code"), "{oops"), (agent("codex"), "= x")] {
            let home = tempfile::tempdir().unwrap();
            let file = agent.config_file(home.path());
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, text).unwrap();
            assert!(matches!(
                agent.entry(home.path(), home.path()),
                Entry::Unreadable { .. }
            ));
            agent.connect(home.path(), &launch()).unwrap_err();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        }
    }

    #[test]
    fn a_file_edited_meanwhile_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("c.json");
        std::fs::write(&file, "theirs").unwrap();
        let error = replace(&file, "what fmem read", "ours").unwrap_err();
        assert!(error.contains("changed while"), "{error}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs");
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_config_stays_a_link_and_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let real = home.path().join("dotfiles.json");
        std::fs::write(&real, "{}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let claude = agent("claude-code");
        let link = claude.config_file(home.path());
        std::os::unix::fs::symlink(&real, &link).unwrap();
        claude.connect(home.path(), &launch()).unwrap();
        assert!(link.is_symlink());
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert!(std::fs::read_to_string(&real).unwrap().contains(ENTRY_KEY));
    }

    /// `claude mcp add` stores a server for one folder unless told otherwise,
    /// and a project can share one in `.mcp.json`.
    #[test]
    fn claude_uses_the_folders_entry_then_the_projects_then_the_users() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("work");
        let folder = project.join("src");
        std::fs::create_dir_all(&folder).unwrap();
        let claude = agent("claude-code");
        let entry = |url: &str| serde_json::json!({ENTRY_KEY: {"url": url}});
        let write = |projects: Value| {
            let user = serde_json::json!({"mcpServers": entry("user"), "projects": projects});
            std::fs::write(claude.config_file(home.path()), user.to_string()).unwrap();
        };
        let url = |folder: &Path| match found(claude.entry(home.path(), folder)) {
            Target::Call(url) => url,
            other => panic!("{other:?}"),
        };
        write(serde_json::json!({}));
        assert_eq!(url(&folder), "user");
        let shared = serde_json::json!({"mcpServers": entry("project")});
        std::fs::write(project.join(".mcp.json"), shared.to_string()).unwrap();
        assert_eq!(url(&folder), "project");
        write(serde_json::json!({project.to_str().unwrap(): {"mcpServers": entry("folder")}}));
        assert_eq!(url(&folder), "folder");
        assert_eq!(url(home.path()), "user");
    }
}
