//! What `fmem monitor` prints.

use std::io::{IsTerminal as _, Write as _};

use ferrosa_memory_core::config::Config;
use ferrosa_memory_core::folder_monitor::grants::{Grant, Wanted};
use ferrosa_memory_core::folder_monitor::ledger::{FolderRow, FolderState};
use ferrosa_memory_core::folder_monitor::select::Skip;

use super::Folder;

/// The folder's path, or its label where only the database knows it.
pub fn name(grant: &Grant) -> String {
    grant
        .path
        .as_ref()
        .map_or_else(|| grant.label.clone(), |path| path.display().to_string())
}

/// What will be read and where its text goes, before anything is read.
pub fn before(grants: &[Grant], config: &Config) -> String {
    let mut out = String::new();
    for grant in grants {
        out.push_str(&format!("Keep in memory: {}\n", name(grant)));
        if !grant.files.is_empty() {
            out.push_str(&format!(
                "  only files matching {}\n",
                grant.files.join(" ")
            ));
        }
    }
    out.push_str(&format!(
        "\n\
         Read: text files in it and in its folders (notes, code, configuration, logs), now and\n\
         whenever they change. Skipped: hidden files, what .gitignore or .fmemignore names,\n\
         build output, and files whose names say they hold secrets. Passwords and keys that are\n\
         recognized in other files are replaced before anything is stored; not every secret can\n\
         be recognized.\n\n\
         The text goes to:\n  \
         the memory database at {}\n",
        config.ferrosa.contact_points.join(", ")
    ));
    if config.embeddings.provider != "synthetic" {
        out.push_str(&format!(
            "  the embedding server at {} (model {})\n",
            config.embeddings.resolved_base_url(),
            config.embeddings.model
        ));
    }
    if config.judge.enabled {
        out.push_str(&format!(
            "  the model that ranks search results, at {} (found passages only)\n",
            config.judge.base_url
        ));
    }
    out.push_str("  agents that search this memory, and the models they use\n\n");
    out
}

/// Whether a check that began after `since` has ended.
pub fn is_done(row: &FolderRow, since: jiff::Timestamp, with_vectors: bool) -> bool {
    if row.last_check.is_none_or(|began| began < since) {
        return false;
    }
    match row.state {
        FolderState::Unavailable => true,
        FolderState::UpToDate => {
            !with_vectors || row.waiting_for_vectors == 0 || row.vector_problem.is_some()
        }
        FolderState::Checking | FolderState::Paused | FolderState::Removing => false,
    }
}

fn state(row: &FolderRow) -> &'static str {
    match row.state {
        FolderState::Checking => "being read",
        FolderState::UpToDate => "up to date",
        FolderState::Paused => "paused",
        FolderState::Unavailable => "UNAVAILABLE, what is stored is kept",
        FolderState::Removing => "being removed",
    }
}

fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A folder's state in a few lines, without the last line end.
pub fn folder(row: &FolderRow) -> String {
    let mut lines = vec![format!(
        "{}: {}. {}, {}",
        row.path,
        state(row),
        count(row.files, "file", "files"),
        count(row.passages, "passage", "passages"),
    )];
    details(row, &mut lines);
    lines.join("\n   ")
}

fn details(row: &FolderRow, lines: &mut Vec<String>) {
    lines.extend(
        row.problem
            .iter()
            .map(|problem| format!("Problem: {problem}")),
    );
    if row.waiting_for_vectors > 0 {
        let files = count(row.waiting_for_vectors, "file", "files");
        lines.push(format!(
            "{files} found by words only, until vectors are stored"
        ));
    }
    if let Some(problem) = &row.vector_problem {
        lines.push(format!("Vectors cannot be stored: {problem}"));
    }
    if row.redacted > 0 {
        lines.push(format!(
            "{} removed",
            count(row.redacted, "secret", "secrets")
        ));
    }
    if row.polled {
        lines.push("Checked every five minutes: the system does not report changes here".into());
    }
    for (reason, n) in &row.skipped {
        lines.push(format!("skipped {n}: {}", reason.describe()));
    }
    let named = |reason: &Skip| !matches!(reason, Skip::Hidden | Skip::Ignored | Skip::BuildOutput);
    let examples: Vec<&str> = row
        .skipped_examples
        .iter()
        .filter(|(_, reason)| named(reason))
        .map(|(path, _)| path.as_str())
        .take(3)
        .collect();
    if !examples.is_empty() {
        lines.push(format!("for example {}", examples.join(", ")));
    }
}

/// One entry of `fmem monitor list`.
pub(super) fn listed(number: usize, listed: &Folder) -> String {
    let mut text = match &listed.row {
        Some(row) => folder(row),
        None => format!("{}: not read yet", name(&listed.grant)),
    };
    if !listed.granted {
        text.push_str("\n   added on another computer, or its grant here is gone; not read here");
    } else if listed.grant.wanted == Wanted::Removed {
        text.push_str("\n   will be removed when a memory server runs");
    }
    format!("{number}. {text}\n")
}

/// One line on a terminal that says how far the import is.
pub struct Progress {
    shown: Option<String>,
}

impl Progress {
    pub fn new() -> Self {
        Self { shown: None }
    }

    pub fn show(&mut self, rows: &[FolderRow]) -> std::io::Result<()> {
        if !std::io::stderr().is_terminal() {
            return Ok(());
        }
        let sum = |of: fn(&FolderRow) -> u64| rows.iter().map(of).sum::<u64>();
        let line = format!(
            "Reading: {} files, {} passages in memory. Ctrl-C stops waiting, not the import.",
            sum(|row| row.files),
            sum(|row| row.passages)
        );
        if self.shown.as_ref() != Some(&line) {
            eprint!("\r\x1b[K{line}");
            std::io::stderr().flush()?;
            self.shown = Some(line);
        }
        Ok(())
    }

    pub fn end(&mut self) -> std::io::Result<()> {
        if self.shown.take().is_some() {
            eprint!("\r\x1b[K");
        }
        std::io::stderr().flush()
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    fn row() -> FolderRow {
        let mut row = FolderRow::new(Uuid::nil(), "notes".into(), "/srv/notes".into(), vec![]);
        row.state = FolderState::UpToDate;
        row
    }

    #[test]
    fn an_import_is_done_after_a_check_that_began_later() {
        let since = jiff::Timestamp::now();
        let mut row = row();
        assert!(!is_done(&row, since, false));
        row.last_check = Some(since);
        row.waiting_for_vectors = 2;
        assert!(is_done(&row, since, false));
        assert!(!is_done(&row, since, true));
        row.vector_problem = Some("no server".into());
        assert!(is_done(&row, since, true));
        // What an earlier check found out says nothing about now.
        row.state = FolderState::Unavailable;
        assert!(is_done(&row, since, true));
        row.last_check = Some(jiff::Timestamp::MIN);
        assert!(!is_done(&row, since, true));
    }

    #[test]
    fn a_folder_shows_its_counts_problem_and_what_was_skipped() {
        let mut row = row();
        (row.files, row.passages) = (1, 3);
        row.problem = Some("gone".into());
        row.skipped.insert(Skip::Format, 2);
        row.skipped_examples.push(("a.pdf".into(), Skip::Format));
        let text = folder(&row);
        for part in [
            "1 file, 3 passages",
            "Problem: gone",
            "skipped 2: a format",
            "a.pdf",
        ] {
            assert!(text.contains(part), "{part:?} in {text}");
        }
    }

    #[test]
    fn the_notice_names_every_place_the_text_goes() {
        let config = r#"
            [ferrosa]
            contact_points = ["db.example:9042"]
            [embeddings]
            base_url = "http://embed.example:11434"
            [judge]
            base_url = "http://judge.example:11434"
        "#;
        let text = before(&[], &toml::from_str(config).unwrap());
        for place in [
            "db.example:9042",
            "embed.example:11434",
            "judge.example:11434",
        ] {
            assert!(text.contains(place), "{place} in {text}");
        }
    }
}
