//! What `fmem monitor` prints.
//!
//! Correctness: names of files come from whoever made the files, so they are
//! printed through [`printable`]. A terminal obeys control characters in them.

use std::io::{IsTerminal as _, Write as _};

use ferrosa_memory_core::config::Config;
use ferrosa_memory_core::folder_monitor::grants::{Grant, Wanted};
use ferrosa_memory_core::folder_monitor::ledger::{FolderRow, FolderState};
use ferrosa_memory_core::folder_monitor::select::Skip;

use super::Folder;

/// Whether a terminal does something else with `c` than show it: control
/// characters, and those that change the direction of the text around them.
fn is_active(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `text` with every character that is not only shown written as an escape.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_active(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// `value` as JSON to print. JSON writes most control characters as escapes
/// itself; the others are written so here, which is the same JSON.
pub fn json(value: &serde_json::Value) -> serde_json::Result<String> {
    let text = serde_json::to_string_pretty(value)?;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c != '\n' && is_active(c) {
            out.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

/// The folder's path, or its label where only the database knows it.
pub fn name(grant: &Grant) -> String {
    let path = grant.path.as_ref().map(|path| path.display().to_string());
    printable(&path.unwrap_or_else(|| grant.label.clone()))
}

/// What will be read and where its text goes, before anything is read.
pub fn before(grants: &[Grant], config: &Config) -> String {
    let mut out = String::new();
    for grant in grants {
        out.push_str(&format!("Keep in memory: {}\n", name(grant)));
        if !grant.files.is_empty() {
            out.push_str(&format!(
                "  only files matching {}\n",
                printable(&grant.files.join(" "))
            ));
        }
    }
    out.push_str(&format!(
        "\n\
         Read: text files in it and in its folders (notes, code, configuration, logs), now and\n\
         whenever they change. Skipped: hidden files, what .gitignore or .fmemignore names,\n\
         build output, backup copies of editors, and files whose names say they hold secrets.\n\n\
         Passwords: keys of a known form, and what is written on the same line after a name such\n\
         as `password:` or `api key =`, are replaced before anything is stored or sent. ANY OTHER\n\
         PASSWORD IS STORED AS IT IS, such as one on a line of its own, in a table, in a sentence\n\
         or after another name (`pw:`, `pin:`). If files here hold such passwords, name them in a\n\
         .fmemignore file first.\n\n\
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
        FolderState::Unavailable | FolderState::Failing => true,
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
        FolderState::Failing => "FAILING and tried again, what is stored is kept",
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
        printable(&row.path),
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
            .map(|problem| format!("Problem: {}", printable(problem))),
    );
    if row.waiting_for_vectors > 0 {
        let files = count(row.waiting_for_vectors, "file", "files");
        lines.push(format!(
            "{files} found by words only, until vectors are stored"
        ));
    }
    if let Some(problem) = &row.vector_problem {
        lines.push(format!("Vectors cannot be stored: {}", printable(problem)));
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
        let mut line = format!("skipped {n}: {}", reason.describe());
        let examples: Vec<String> = row
            .skipped_examples
            .iter()
            .filter(|(_, of)| of == reason && is_news(*reason))
            .map(|(path, _)| printable(path))
            .collect();
        if !examples.is_empty() {
            line.push_str(&format!(" ({}", examples.join(", ")));
            line.push_str(if examples.len() as u64 == *n {
                ")"
            } else {
                ", ...)"
            });
        }
        lines.push(line);
    }
}

/// Whether a person may not expect that something is skipped for `reason`.
fn is_news(reason: Skip) -> bool {
    !matches!(reason, Skip::Hidden | Skip::Ignored | Skip::BuildOutput)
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
        for state in [FolderState::Unavailable, FolderState::Failing] {
            row.state = state;
            assert!(is_done(&row, since, true));
        }
        row.last_check = Some(jiff::Timestamp::MIN);
        assert!(!is_done(&row, since, true));
    }

    #[test]
    fn a_folder_shows_its_counts_problem_and_what_was_skipped() {
        let mut row = row();
        (row.files, row.passages) = (1, 3);
        row.problem = Some("gone".into());
        row.skipped = [(Skip::Format, 2), (Skip::NotText, 1), (Skip::Ignored, 1)].into();
        for (path, reason) in [
            ("a.pdf", Skip::Format),
            ("data", Skip::NotText),
            ("tmp", Skip::Ignored),
        ] {
            row.skipped_examples.push((path.into(), reason));
        }
        let text = folder(&row);
        for part in ["1 file, 3 passages", "Problem: gone", "skipped 2: a format"] {
            assert!(text.contains(part), "{part:?} in {text}");
        }
        assert!(text.contains(" (a.pdf, ...)"), "{text}");
        assert!(text.contains(" (data)"), "{text}");
        assert!(!text.contains("tmp"), "{text}");
    }

    /// Names, wherever they are printed, cannot act on the terminal.
    #[test]
    fn names_cannot_control_the_terminal() {
        let bad = "a\u{1b}]0;x\u{7}\r\u{9b}2J\u{202e}\n.pdf";
        let mut row = row();
        row.path = bad.into();
        row.problem = Some(bad.into());
        row.vector_problem = Some(bad.into());
        row.skipped.insert(Skip::Format, 1);
        row.skipped_examples.push((bad.into(), Skip::Format));
        let grant = Grant {
            id: Uuid::nil(),
            tenant: Uuid::nil(),
            path: Some(bad.into()),
            label: bad.into(),
            files: vec![bad.into()],
            wanted: Wanted::Active,
        };
        let config = toml::from_str("[ferrosa]\ncontact_points = [\"db:9042\"]").unwrap();
        let listed = listed(
            1,
            &Folder {
                grant: grant.clone(),
                granted: true,
                row: Some(row),
            },
        );
        let value = serde_json::json!({ "path": bad, "name": "Übersicht" });
        let json = json(&value).unwrap();
        for text in [&before(&[grant], &config), &listed, &json] {
            assert!(!text.contains(|c| c != '\n' && is_active(c)), "{text:?}");
        }
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            value
        );
        assert_eq!(printable("Übersicht 2026.md"), "Übersicht 2026.md");
        assert_eq!(printable("a\nb"), "a\\nb");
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
        assert!(text.contains("ANY OTHER\nPASSWORD IS STORED AS IT IS"));
    }
}
