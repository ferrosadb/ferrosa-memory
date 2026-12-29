//! A folder on disk against the mock storage, one check at a time.

use std::collections::BTreeMap;

use super::*;
use crate::folder_monitor::grants::Wanted;
use tokio::sync::watch;

use crate::folder_monitor::logs::PART_BYTES;
use crate::folder_monitor::lookup::{self, FolderHits, FolderQuery};
use crate::folder_monitor::vectors::Embedder;
use crate::storage::mock::MockStorage;

const TENANT: Uuid = Uuid::from_u128(7);

struct Setup {
    dir: tempfile::TempDir,
    storage: Arc<MockStorage>,
    grant: Grant,
}

impl Setup {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("notes");
        std::fs::create_dir(&root).unwrap();
        let setup = Self {
            dir,
            storage: Arc::new(MockStorage::new()),
            grant: Grant {
                id: Uuid::from_u128(1),
                tenant: TENANT,
                path: Some(root),
                label: "notes".into(),
                files: Vec::new(),
                wanted: Wanted::Active,
            },
        };
        for (path, text) in files {
            setup.write(path, text);
        }
        setup
    }

    fn at(&self, path: &str) -> PathBuf {
        self.grant.path.as_ref().unwrap().join(path)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.at(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn rename(&self, from: &str, to: &str) {
        std::fs::rename(self.at(from), self.at(to)).unwrap();
    }

    fn partitions(&self) -> Partitions {
        Partitions::of(TENANT, self.grant.id)
    }

    /// A task as a restarted server would have it.
    async fn start(&self) -> Task {
        let mut task = self.create();
        task.task.load().await.unwrap();
        task
    }

    /// The same before it has read anything back.
    fn create(&self) -> Task {
        let (stop, stopping) = watch::channel(false);
        let (report, inbox) = channel(stopping);
        let embedder = Embedder::synthetic();
        let vectors = Vectors::new(self.storage.clone(), TENANT, self.grant.id, embedder);
        let mut task =
            FolderTask::new(self.storage.clone(), self.grant.clone(), vectors, report).unwrap();
        // What the system reports comes at a time of its own. The tests say
        // what changed.
        task.system = channel(stop.subscribe()).0;
        Task { task, inbox, stop }
    }

    /// How many passages and rows of the ledger are stored.
    async fn row_counts(&self) -> (usize, usize) {
        let Partitions {
            passages, files, ..
        } = self.partitions();
        (
            self.rows(passages).await.len(),
            self.rows(files).await.len(),
        )
    }

    async fn search(&self, text: &str) -> FolderHits {
        let query = FolderQuery {
            text,
            vector: None,
            limit: 50,
            text_weight: 2.5,
            vector_weight: 1.5,
        };
        let hits = lookup::search(&*self.storage, &context(TENANT), &query).await;
        assert_eq!(hits.notes, Vec::<String>::new());
        hits
    }

    /// `file:lines` of each result.
    async fn found(&self, text: &str) -> Vec<String> {
        let hits = self.search(text).await;
        let mut all: Vec<String> = hits
            .locations
            .values()
            .map(|at| {
                format!(
                    "{}:{}",
                    at["file"].as_str().unwrap(),
                    at["lines"].as_str().unwrap()
                )
            })
            .collect();
        all.sort();
        all
    }

    /// The text a reader gets for each file, read passage by passage.
    async fn contents(&self) -> BTreeMap<String, String> {
        let ctx = context(TENANT);
        let partitions = self.partitions();
        let ids: Vec<Uuid> = self.rows(partitions.passages).await;
        let mut files: BTreeMap<String, BTreeMap<i32, String>> = BTreeMap::new();
        for id in ids {
            let row = lookup::read_passage(&*self.storage, &ctx, partitions.passages, id).await;
            if let Some(row) = row.unwrap() {
                files
                    .entry(row.title)
                    .or_default()
                    .insert(row.ordinal, row.content);
            }
        }
        let join = |texts: BTreeMap<i32, String>| texts.into_values().collect::<Vec<_>>().join("|");
        files
            .into_iter()
            .map(|(path, texts)| (path, join(texts)))
            .collect()
    }

    async fn rows(&self, partition: Uuid) -> Vec<Uuid> {
        let rows = self.storage.document_chunks.lock().await;
        rows.iter()
            .filter(|row| row.session_id == partition)
            .map(|row| row.chunk_id)
            .collect()
    }

    async fn folder(&self) -> FolderRow {
        ledger::get_folder(&*self.storage, &context(TENANT), self.grant.id)
            .await
            .unwrap()
            .unwrap()
    }

    async fn passage(&self, text: &str) -> crate::types::DocumentChunk {
        let id = self.search(text).await.results[0].id;
        self.storage
            .document_chunk_get(&context(TENANT), self.partitions().passages, id)
            .await
            .unwrap()
            .unwrap()
    }
}

struct Task {
    task: FolderTask<MockStorage>,
    inbox: Inbox,
    stop: watch::Sender<bool>,
}

impl Task {
    async fn check(&mut self, places: &[&str]) -> anyhow::Result<()> {
        let places = places.iter().map(|place| (*place).to_owned()).collect();
        self.task.check(places, &self.inbox).await
    }

    /// Check everything and read every log to its end.
    async fn check_all(&mut self) {
        self.check(&[""]).await.unwrap();
        self.read_logs().await.unwrap();
    }

    async fn read_logs(&mut self) -> anyhow::Result<()> {
        while !self.task.reading.is_empty() {
            self.task.read_log().await?;
        }
        Ok(())
    }

    async fn store_all_vectors(&mut self) {
        while let Some(path) = self.task.next_waiting() {
            self.task.store_vectors(path, || true).await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_folder_is_found_by_words_and_by_file_name() {
    let setup = Setup::new(&[
        (
            "guide.md",
            "# Setup\n\nInstall the compiler.\n\n# Use\n\nRun the tool.",
        ),
        ("src/retryPolicy.rs", "fn wait() {}\n"),
        ("photo.png", "x"),
    ]);
    setup.start().await.check_all().await;

    assert_eq!(
        setup.found("how is a compiler installed").await,
        ["guide.md:1-3"]
    );
    assert_eq!(
        setup.found("retry policy").await,
        ["src/retryPolicy.rs:1-1"]
    );
    let hit = &setup.search("compiler").await.results[0];
    assert!(hit.prev_chunk_id.is_none() && hit.next_chunk_id.is_some());

    let folder = setup.folder().await;
    assert_eq!((folder.files, folder.passages), (2, 3));
    assert_eq!(folder.state, FolderState::UpToDate);
    assert_eq!(folder.skipped, BTreeMap::from([(Skip::Format, 1)]));
    assert!(!folder.interrupted);
}

#[tokio::test]
async fn edits_renames_and_deletions_are_followed() {
    let setup = Setup::new(&[
        ("a.md", "# One\n\nalpha text\n\n# Two\n\nbeta text"),
        ("b.md", "gamma text"),
        ("dir/c.md", "delta text"),
    ]);
    let mut task = setup.start().await;
    task.check_all().await;
    let beta = setup.passage("beta").await.chunk_id;

    setup.write("a.md", "# One\n\nomega text\n\n# Two\n\nbeta text");
    task.check(&["a.md"]).await.unwrap();
    assert_eq!(setup.found("alpha").await, Vec::<String>::new());
    assert_eq!(setup.found("omega").await, ["a.md:1-3"]);
    assert_eq!(
        setup.passage("beta").await.chunk_id,
        beta,
        "an unchanged passage was rewritten"
    );

    // A new file under the old name, as after `mv b.md old.md; ... > b.md`.
    setup.rename("b.md", "old.md");
    setup.write("b.md", "epsilon text");
    setup.rename("dir", "moved");
    task.check(&["b.md", "old.md", "dir", "moved"])
        .await
        .unwrap();
    assert_eq!(setup.found("gamma").await, ["old.md:1-1"]);
    assert_eq!(setup.found("epsilon").await, ["b.md:1-1"]);
    assert_eq!(setup.found("delta").await, ["moved/c.md:1-1"]);

    std::fs::remove_dir_all(setup.at("moved")).unwrap();
    std::fs::remove_file(setup.at("old.md")).unwrap();
    task.check(&["moved", "old.md"]).await.unwrap();
    assert_eq!(setup.found("gamma delta").await, Vec::<String>::new());
    let folder = setup.folder().await;
    assert_eq!((folder.files, folder.passages), (2, 3));
    assert_eq!(setup.rows(setup.partitions().passages).await.len(), 3);
    assert_eq!(setup.rows(setup.partitions().files).await.len(), 2);
}

#[tokio::test]
async fn a_renamed_file_keeps_its_passages_and_vectors() {
    let setup = Setup::new(&[("a.md", "some text"), ("b.md", "other words")]);
    let mut task = setup.start().await;
    task.check_all().await;
    assert_eq!(setup.folder().await.waiting_for_vectors, 2);
    task.store_all_vectors().await;
    assert_eq!(setup.folder().await.waiting_for_vectors, 0);
    let before = setup.passage("some").await;
    assert!(before.chunk_embedding.is_some());

    setup.rename("a.md", "c.md");
    task.check_all().await;
    assert_eq!(setup.passage("some").await.updated_at, before.updated_at);
    assert_eq!(setup.found("some").await, ["c.md:1-1"]);
    assert_eq!(setup.folder().await.waiting_for_vectors, 0);

    // Nothing is left to do for a server that starts now.
    let task = setup.start().await;
    assert!(task.task.waiting.is_empty());
}

/// Every write may be the last one before a crash. Whatever is stored then,
/// a reader sees each file as it was before or as it is now, and the next
/// start ends with exactly what a fresh import has.
#[tokio::test]
async fn a_crash_at_any_write_is_repaired_and_never_visible() {
    let log = |lines: usize| -> String {
        (0..lines)
            .map(|n| format!("entry {n} {}\n", "x".repeat(990)))
            .collect()
    };
    let long = usize::try_from(PART_BYTES).unwrap() / 1000 + 20;
    let old = [
        ("a.md", "# One\n\nalpha\n\n# Two\n\nbeta".to_owned()),
        ("b.md", "gamma".to_owned()),
        ("gone.md", "delta".to_owned()),
        ("app.log", log(long)),
        ("gone.log", log(3)),
    ];
    let mut crashes = 0;
    loop {
        let setup = Setup::new(&[]);
        for (path, text) in &old {
            setup.write(path, text);
        }
        setup.start().await.check_all().await;
        let before = setup.contents().await;

        setup.write("a.md", "# One\n\nomega\n\n# Two\n\nbeta");
        setup.rename("b.md", "c.md");
        setup.write("new.md", "epsilon");
        std::fs::remove_file(setup.at("gone.md")).unwrap();
        std::fs::remove_file(setup.at("gone.log")).unwrap();
        setup.write("app.log", &log(2 * long));

        let mut task = setup.start().await;
        *setup.storage.folder_writes_left.lock().unwrap() = Some(crashes);
        let finished = task.check(&[""]).await.is_ok() && task.read_logs().await.is_ok();
        *setup.storage.folder_writes_left.lock().unwrap() = None;
        drop(task);
        let during = setup.contents().await;

        setup.start().await.check_all().await;
        let after = setup.contents().await;
        for (path, text) in &during {
            let versions = [before.get(path), after.get(path)];
            // A long log grows part by part.
            let partial = path == "app.log" && after[path].starts_with(text.as_str());
            assert!(
                partial || versions.contains(&Some(text)),
                "write {crashes}: {path}"
            );
        }
        let fresh = Setup::new(&[]);
        for path in ["a.md", "c.md", "new.md", "app.log"] {
            fresh.write(path, &std::fs::read_to_string(setup.at(path)).unwrap());
        }
        fresh.start().await.check_all().await;
        assert_eq!(after, fresh.contents().await, "write {crashes}");
        let rows = (setup.row_counts().await, fresh.row_counts().await);
        assert_eq!(rows.0, rows.1, "write {crashes} left rows behind");
        if finished {
            break;
        }
        crashes += 1;
    }
    assert!(crashes > 20, "only {crashes} writes were tried");
}

#[tokio::test]
async fn a_folder_that_is_not_there_or_is_another_one_deletes_nothing() {
    let setup = Setup::new(&[("a.md", "alpha")]);
    let mut task = setup.start().await;
    task.check_all().await;

    let aside = setup.dir.path().join("aside");
    std::fs::rename(setup.at(""), &aside).unwrap();
    task.check_all().await;
    assert_eq!(setup.folder().await.state, FolderState::Unavailable);
    assert_eq!(setup.found("alpha").await, ["a.md:1-1"]);

    // What an unmounted disk leaves at its mount point.
    std::fs::create_dir(setup.at("")).unwrap();
    setup.start().await.check_all().await;
    assert_eq!(setup.folder().await.state, FolderState::Unavailable);
    assert_eq!(setup.found("alpha").await, ["a.md:1-1"]);

    std::fs::remove_dir(setup.at("")).unwrap();
    std::fs::rename(&aside, setup.at("")).unwrap();
    std::fs::remove_file(setup.at("a.md")).unwrap();
    task.check_all().await;
    assert_eq!(setup.folder().await.state, FolderState::UpToDate);
    assert_eq!(setup.found("alpha").await, Vec::<String>::new());
}

#[tokio::test]
async fn a_file_that_cannot_be_read_now_is_kept() {
    use std::os::unix::fs::PermissionsExt as _;
    let setup = Setup::new(&[("shut/a.md", "alpha"), ("b.md", "beta")]);
    let mut task = setup.start().await;
    task.check_all().await;
    let mode = |mode| {
        for path in ["b.md", "shut"] {
            std::fs::set_permissions(setup.at(path), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
    };
    mode(0o000);
    task.check_all().await;
    let kept = setup.found("alpha beta").await;
    let skipped = setup.folder().await.skipped;
    mode(0o755);
    assert_eq!(kept, ["b.md:1-1", "shut/a.md:1-1"]);
    assert_eq!(skipped, BTreeMap::from([(Skip::Unreadable, 2)]));

    // Ignoring them is lasting, and takes them out.
    setup.write(".fmemignore", "shut/\nb.md\n");
    task.check_all().await;
    assert_eq!(setup.found("alpha beta").await, Vec::<String>::new());
    assert_eq!(
        setup.rows(setup.partitions().passages).await,
        Vec::<Uuid>::new()
    );
}

#[tokio::test]
async fn forgotten_text_stays_out_until_it_is_restored() {
    let secret = "The launch date is the third of May and stays between us.";
    let setup = Setup::new(&[
        (
            "plan.md",
            &format!("# Plan\n\n{secret}\n\n# Rest\n\nother words"),
        ),
        ("copy.md", secret),
    ]);
    let ctx = context(TENANT);
    let mut task = setup.start().await;
    task.check_all().await;
    assert_eq!(setup.found("launch date").await.len(), 2);

    let hit = setup.passage("plan launch date").await;
    suppress::forget(&*setup.storage, &ctx, &hit, false)
        .await
        .unwrap();
    assert!(
        !setup
            .found("launch date")
            .await
            .contains(&"plan.md:1-3".to_owned())
    );

    // Also in the other file, after an edit, a new copy and a restart.
    task.check_all().await;
    assert_eq!(setup.found("launch date").await, Vec::<String>::new());
    setup.write(
        "plan.md",
        &format!("# Plan\n\nnew first line\n\n{secret}\n\n# Rest\n\nother words"),
    );
    setup.write("again.md", &format!("Intro.\n\n{secret}\n"));
    setup.start().await.check_all().await;
    assert_eq!(setup.found("launch date").await, Vec::<String>::new());
    assert_eq!(setup.found("other words").await, ["plan.md:7-9"]);
    let stored = setup.storage.document_chunks.lock().await.clone();
    assert!(
        !format!("{stored:?}").contains("third of May"),
        "the text is still stored"
    );

    let folder = suppress::restore(&*setup.storage, &ctx, hit.chunk_id)
        .await
        .unwrap();
    assert_eq!(folder, Some(setup.grant.id));
    task.check_all().await;
    assert_eq!(setup.found("launch date").await.len(), 3);
    assert_eq!(
        setup.rows(setup.partitions().forgotten).await,
        Vec::<Uuid>::new()
    );

    let hit = setup.passage("launch date").await;
    suppress::forget(&*setup.storage, &ctx, &hit, true)
        .await
        .unwrap();
    assert!(
        suppress::restore(&*setup.storage, &ctx, hit.chunk_id)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_restored_passage_of_an_unchanged_file_comes_back() {
    let setup = Setup::new(&[("a.md", "alpha text that somebody wants back")]);
    let mut task = setup.start().await;
    task.check_all().await;
    let hit = setup.passage("alpha").await;
    let ctx = context(TENANT);
    // Restored before any check saw that it was forgotten.
    suppress::forget(&*setup.storage, &ctx, &hit, false)
        .await
        .unwrap();
    suppress::restore(&*setup.storage, &ctx, hit.chunk_id)
        .await
        .unwrap();
    assert_eq!(setup.found("alpha").await, Vec::<String>::new());
    task.check_all().await;
    assert_eq!(setup.found("alpha").await, ["a.md:1-1"]);
}

#[tokio::test]
async fn an_appended_log_is_read_from_its_open_part_only() {
    let line = |n: usize| format!("entry{n} {}\n", "x".repeat(990));
    let many = usize::try_from(PART_BYTES).unwrap() / 1000 * 3;
    let text: String = (0..many).map(line).collect();
    let setup = Setup::new(&[("app.log", &text)]);
    let mut task = setup.start().await;
    task.check_all().await;
    let first = setup.passage("entry0").await;
    assert_eq!(setup.found(&format!("entry{}", many - 1)).await.len(), 1);

    let last = format!("entry{many}");
    setup.write("app.log", &format!("{text}{}", line(many)));
    task.check(&["app.log"]).await.unwrap();
    assert_eq!(setup.found(&last).await.len(), 1);
    assert_eq!(setup.passage("entry0").await.updated_at, first.updated_at);

    // Every passage is reachable from the first one, over the parts.
    let (ctx, partition) = (context(TENANT), setup.partitions().passages);
    let (mut next, mut seen) = (Some(first.chunk_id), 0);
    while let Some(id) = next {
        let row = lookup::read_passage(&*setup.storage, &ctx, partition, id)
            .await
            .unwrap()
            .unwrap();
        (next, seen) = (row.next_chunk_id, seen + 1);
    }
    assert_eq!(seen, setup.rows(partition).await.len());

    // Rotated: the old one keeps its text, the new one starts over.
    setup.rename("app.log", "app.log.1");
    setup.write("app.log", "entry9000 fresh\n");
    task.check(&["app.log", "app.log.1"]).await.unwrap();
    assert_eq!(setup.found("entry9000").await, ["app.log:1-1"]);
    assert_eq!(setup.found("entry0").await, ["app.log.1:1-2"]);

    // Cut short and written again, longer than before.
    let other: String = (0..=many)
        .map(|n| line(n).replace("entry", "other"))
        .collect();
    setup.write("app.log.1", &other);
    task.check(&["app.log.1"]).await.unwrap();
    assert_eq!(setup.found("entry0").await, Vec::<String>::new());
    assert_eq!(setup.found("other0").await, ["app.log.1:1-2"]);
}

/// Where capitals do not matter, a folder and a file in it may be reported as
/// if they had nothing to do with each other. The file is listed twice then.
#[tokio::test]
async fn a_new_file_listed_twice_is_stored_once() {
    let setup = Setup::new(&[]);
    let mut task = setup.start().await;
    task.check_all().await;
    let mut places = Vec::new();
    for n in 0..10 {
        setup.write(&format!("d{n}/a.md"), "alpha");
        places.extend([format!("d{n}"), format!("d{n}/a.md")]);
    }
    let places: Vec<&str> = places.iter().map(String::as_str).collect();
    task.check(&places).await.unwrap();
    assert_eq!(setup.row_counts().await, (10, 10));
}

/// A file's name with other capitals is another name for the same file on most
/// Macs, and another file elsewhere. Either way nothing is lost.
#[tokio::test]
async fn a_file_whose_name_changes_only_in_case_is_kept() {
    let setup = Setup::new(&[("notes.md", "alpha"), ("dir/b.md", "beta")]);
    let mut task = setup.start().await;
    task.check_all().await;
    setup.rename("notes.md", "Notes.md");
    setup.rename("dir", "Dir");
    let expected = ["Dir/b.md:1-1", "Notes.md:1-1"];
    // As the system reports it: both spellings changed.
    task.check(&["notes.md", "Notes.md", "dir", "Dir"])
        .await
        .unwrap();
    assert_eq!(setup.found("alpha beta").await, expected);
    task.check_all().await;
    assert_eq!(setup.found("alpha beta").await, expected);
    assert_eq!(setup.row_counts().await, (2, 2));

    // Back, with an edit, and only the old spelling is reported.
    setup.rename("Notes.md", "notes.md");
    setup.write("notes.md", "gamma alpha");
    task.check(&["Notes.md", "notes.md"]).await.unwrap();
    task.check_all().await;
    assert_eq!(setup.found("gamma").await, ["notes.md:1-1"]);
    assert_eq!(setup.row_counts().await, (2, 2));
}

#[tokio::test]
async fn names_that_change_places_keep_their_own_text() {
    let setup = Setup::new(&[("a.md", "alpha"), ("b.md", "beta"), ("c.md", "gamma")]);
    let mut task = setup.start().await;
    task.check_all().await;
    setup.rename("c.md", "d.md");
    setup.rename("b.md", "c.md");
    setup.rename("a.md", "b.md");
    task.check(&["a.md", "b.md", "c.md", "d.md"]).await.unwrap();
    for (word, at) in [("alpha", "b.md"), ("beta", "c.md"), ("gamma", "d.md")] {
        assert_eq!(setup.found(word).await, [format!("{at}:1-1")]);
    }
    assert_eq!(setup.row_counts().await, (3, 3));
}

/// The file's old place cannot be looked at, so it cannot be told whether the
/// file is still there. That is no reason to stop reading the folder.
#[tokio::test]
async fn a_file_moved_out_of_a_folder_that_is_shut_since_is_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let setup = Setup::new(&[("shut/a.md", "alpha"), ("b.md", "beta")]);
    let mut task = setup.start().await;
    task.check_all().await;
    setup.rename("shut/a.md", "a.md");
    setup.write("new.md", "gamma");
    let mode = |mode| {
        std::fs::set_permissions(setup.at("shut"), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o000);
    let checked = task.check(&[""]).await;
    let found = setup.found("alpha gamma").await;
    let folder = setup.folder().await;
    mode(0o755);
    checked.unwrap();
    assert_eq!(found, ["a.md:1-1", "new.md:1-1", "shut/a.md:1-1"]);
    assert_eq!(folder.state, FolderState::UpToDate);
    task.check_all().await;
    assert_eq!(setup.found("alpha gamma").await, ["a.md:1-1", "new.md:1-1"]);
}

/// The row of a file at a place outside the folder, as only a damaged database
/// has it.
#[tokio::test]
async fn a_stored_path_that_leaves_the_folder_is_removed() {
    let setup = Setup::new(&[("a.md", "alpha")]);
    setup.start().await.check_all().await;
    let ctx = context(TENANT);
    let ledger = ledger::Ledger {
        storage: &*setup.storage,
        ctx: &ctx,
        files: setup.partitions().files,
    };
    let id = setup.rows(setup.partitions().files).await[0];
    let mut row = ledger.get(id).await.unwrap().unwrap();
    row.path = "../a.md".into();
    ledger.put(&row).await.unwrap();
    setup.start().await.check_all().await;
    assert_eq!(setup.found("alpha").await, ["a.md:1-1"]);
    assert_eq!(setup.row_counts().await, (1, 1));
}

/// A task knows one row for a path. A second one, in a database that was
/// changed or restored by hand, would be found for ever.
#[tokio::test]
async fn a_second_row_for_a_path_is_removed() {
    let setup = Setup::new(&[("a.md", "alpha"), ("b.md", "beta"), ("c.md", "gamma")]);
    setup.start().await.check_all().await;
    let ctx = context(TENANT);
    let ledger = ledger::Ledger {
        storage: &*setup.storage,
        ctx: &ctx,
        files: setup.partitions().files,
    };
    for id in setup.rows(setup.partitions().files).await {
        let mut row = ledger.get(id).await.unwrap().unwrap();
        row.path = "a.md".into();
        ledger.put(&row).await.unwrap();
    }
    setup.start().await.check_all().await;
    assert_eq!(
        setup.found("alpha beta gamma").await,
        ["a.md:1-1", "b.md:1-1", "c.md:1-1"]
    );
    assert_eq!(setup.row_counts().await, (3, 3));
}

/// A failure is in the list while it lasts and leaves it afterwards.
#[tokio::test]
async fn a_check_that_fails_is_shown_until_one_ends() {
    let setup = Setup::new(&[("a.md", "alpha")]);
    let mut task = setup.start().await;
    task.check_all().await;
    let since = Timestamp::now();
    setup.write("a.md", "beta");
    *setup.storage.folder_writes_left.lock().unwrap() = Some(1);
    let error = task.check(&[""]).await.unwrap_err();
    *setup.storage.folder_writes_left.lock().unwrap() = None;
    task.task.show_failure(&error).await;
    let folder = setup.folder().await;
    assert_eq!(folder.state, FolderState::Failing);
    assert!(folder.problem.is_some() && folder.last_check >= Some(since));

    // The next attempt does not say that all is well before it is.
    task.task.load().await.unwrap();
    assert_eq!(setup.folder().await.state, FolderState::Failing);
    task.check_all().await;
    let folder = setup.folder().await;
    assert_eq!(
        (folder.state, folder.problem),
        (FolderState::UpToDate, None)
    );
    assert_eq!(setup.found("beta").await, ["a.md:1-1"]);
}

/// The database may fail before a task has read back what is stored. Saying so
/// must not take away what tells the folder from an empty one in its place.
#[tokio::test]
async fn a_failure_at_the_start_keeps_the_folder_row() {
    let setup = Setup::new(&[("a.md", "alpha")]);
    setup.start().await.check_all().await;
    let before = setup.folder().await;
    let mut task = setup.create();
    let error = anyhow::anyhow!("no answer");
    task.task.show_failure(&error).await;
    let after = setup.folder().await;
    assert_eq!(after.state, FolderState::Failing);
    assert_eq!(
        (after.inode, after.files, after.interrupted),
        (before.inode, 1, false)
    );
}

/// A log of this many parts.
fn long_log(parts: usize) -> String {
    let lines = usize::try_from(PART_BYTES).unwrap() * parts / 1000;
    let line = |n| format!("entry{n} {}\n", "x".repeat(990));
    (0..=lines).map(line).collect()
}

#[tokio::test]
async fn a_long_log_does_not_hold_up_other_files() {
    let setup = Setup::new(&[("big.log", &long_log(20)), ("z.md", "zeta")]);
    let mut task = setup.start().await;
    task.check(&[""]).await.unwrap();
    // The file is in, the log only partly, and the list says so.
    assert_eq!(setup.found("zeta").await, ["z.md:1-1"]);
    assert_eq!(setup.found("entry0").await.len(), 1);
    assert_eq!(setup.found("entry300").await, Vec::<String>::new());
    assert_eq!(setup.folder().await.state, FolderState::Checking);

    // Another file is read, and gets its vectors, while the log is being read.
    setup.write("y.md", "ypsilon");
    task.check(&["y.md"]).await.unwrap();
    assert_eq!(setup.found("ypsilon").await, ["y.md:1-1"]);
    assert_eq!(setup.folder().await.state, FolderState::Checking);
    let end = Instant::now() + GATHER;
    task.task.read_log_last = true;
    assert!(task.task.step(&task.inbox, end, true).await.unwrap());
    assert!(setup.passage("ypsilon").await.chunk_embedding.is_some());
    assert_eq!(setup.found("entry300").await, Vec::<String>::new());

    task.read_logs().await.unwrap();
    assert_eq!(setup.found("entry300").await.len(), 1);
    let folder = setup.folder().await;
    assert_eq!(folder.state, FolderState::UpToDate);
    assert!(!folder.interrupted);
}

/// Storing the vectors of a log may take hours. A change and the next check of
/// everything end that at the next passage.
#[tokio::test]
async fn vectors_of_a_long_log_do_not_hold_up_a_check() {
    let setup = Setup::new(&[("big.log", &long_log(3))]);
    let mut task = setup.start().await;
    task.check_all().await;
    let vectors = async || {
        let rows = setup.storage.document_chunks.lock().await;
        let with = rows.iter().filter(|row| row.chunk_embedding.is_some());
        with.count()
    };
    let (now, hour) = (Instant::now(), Instant::now() + FULL_CHECK);

    // Only the time ends it where the system reports nothing.
    assert!(task.task.step(&task.inbox, now, false).await.unwrap());
    assert_eq!(vectors().await, 1);
    // A change was reported.
    task.task.report.send(Event::Changed("a.md".into()));
    assert!(task.task.step(&task.inbox, hour, false).await.unwrap());
    assert_eq!(vectors().await, 1, "went on after a change");
    assert_eq!(setup.folder().await.waiting_for_vectors, 1);
    // It is time to look at files with several names.
    task.task.linked.insert("a.md".into());
    task.task.look_at_linked = now;
    assert!(task.task.step(&task.inbox, hour, true).await.unwrap());
    assert_eq!(vectors().await, 1, "went on past the look");
    task.task.linked.clear();
    // Changes are being gathered until then.
    assert!(task.task.step(&task.inbox, hour, true).await.unwrap());
    assert!(vectors().await > 10);
    assert_eq!(setup.folder().await.waiting_for_vectors, 0);
}

/// While a folder fails, a request to look at it does not wait for the next
/// attempt.
#[tokio::test]
async fn a_request_ends_the_wait_after_a_failure() {
    use futures_util::FutureExt as _;
    let setup = Setup::new(&[]);
    let mut task = setup.create();
    let wait = Duration::from_secs(60 * 60);
    task.task.report.send(Event::Changed("a.md".into()));
    assert!(until_retry(&mut task.inbox, wait).now_or_never().is_none());
    task.task.report.send(Event::Look);
    assert!(until_retry(&mut task.inbox, wait).now_or_never().is_some());
}

/// The first check of everything after a long log grew also sees an edit in its
/// middle.
#[tokio::test]
async fn a_full_check_compares_a_long_log_that_grew() {
    let text = long_log(70);
    let setup = Setup::new(&[("a.log", &text)]);
    let mut task = setup.start().await;
    task.check_all().await;
    let edited = text.replacen("entry777 ", "other777 ", 1);
    setup.write("a.log", &format!("{edited}entry9999999 more\n"));
    task.check_all().await;
    assert_eq!(setup.found("entry777").await, Vec::<String>::new());
    assert_eq!(setup.found("other777").await.len(), 1);
    // Compared, so there is nothing left to do.
    task.check(&[""]).await.unwrap();
    assert!(task.task.reading.is_empty());
}

#[tokio::test]
async fn a_log_that_changes_while_it_is_read_is_stored_as_it_is_in_the_end() {
    let text = long_log(12);
    let edited = text.replacen("entry20 ", "other20 ", 1);
    for (name, change) in [
        ("edited", edited),
        ("cut short", text[..PART_BYTES as usize * 2].to_owned()),
        ("replaced", "entry1 only\n".to_owned()),
    ] {
        let setup = Setup::new(&[("a.log", &text)]);
        let mut task = setup.start().await;
        task.check(&[""]).await.unwrap();
        assert!(!task.task.reading.is_empty());
        setup.write("a.log", &change);
        task.check(&["a.log"]).await.unwrap();
        task.read_logs().await.unwrap();
        let fresh = Setup::new(&[("a.log", &change)]);
        fresh.start().await.check_all().await;
        assert_eq!(setup.contents().await, fresh.contents().await, "{name}");
        assert_eq!(setup.row_counts().await, fresh.row_counts().await, "{name}");
    }

    let setup = Setup::new(&[("a.log", &text)]);
    let mut task = setup.start().await;
    task.check(&[""]).await.unwrap();
    std::fs::remove_file(setup.at("a.log")).unwrap();
    task.task.read_log().await.unwrap();
    let places = task.inbox.places();
    assert_eq!(places, BTreeSet::from(["a.log".to_owned()]));
    task.check(&["a.log"]).await.unwrap();
    assert_eq!(setup.row_counts().await, (0, 0));
    assert_eq!(setup.folder().await.state, FolderState::UpToDate);
}

/// An edit that does not change a log's length, far from its end.
#[tokio::test]
async fn an_edit_inside_a_log_is_followed() {
    let text = long_log(6);
    let setup = Setup::new(&[("a.log", &text)]);
    let mut task = setup.start().await;
    task.check_all().await;
    let first = setup.passage("entry0").await;
    setup.write("a.log", &text.replacen("entry20 ", "other20 ", 1));
    task.check(&["a.log"]).await.unwrap();
    task.read_logs().await.unwrap();
    assert_eq!(setup.found("entry20").await, Vec::<String>::new());
    assert_eq!(setup.found("other20").await.len(), 1);
    assert_eq!(setup.passage("entry0").await.updated_at, first.updated_at);
}

#[tokio::test]
async fn a_passage_forgotten_while_a_log_is_read_stays_out() {
    let setup = Setup::new(&[("a.log", &long_log(12))]);
    let ctx = context(TENANT);
    let mut task = setup.start().await;
    task.check(&[""]).await.unwrap();
    let hit = setup.passage("entry50").await;
    suppress::forget(&*setup.storage, &ctx, &hit, false)
        .await
        .unwrap();
    task.check_all().await;
    assert_eq!(setup.found("entry50").await, Vec::<String>::new());
    assert!(task.inbox.quiet(), "the check asks for another one");
    // Settled: the next check reads nothing.
    task.check(&[""]).await.unwrap();
    assert!(task.task.reading.is_empty());

    suppress::restore(&*setup.storage, &ctx, hit.chunk_id)
        .await
        .unwrap();
    task.check_all().await;
    assert_eq!(setup.found("entry50").await.len(), 1);
    assert_eq!(setup.rows(setup.partitions().forgotten).await.len(), 0);
    let fresh = Setup::new(&[("a.log", &long_log(12))]);
    fresh.start().await.check_all().await;
    assert_eq!(setup.contents().await, fresh.contents().await);
    assert_eq!(setup.row_counts().await, fresh.row_counts().await);
}

/// The list follows checks of one place too.
#[tokio::test]
async fn what_is_skipped_is_listed_as_it_changes() {
    let setup = Setup::new(&[("a.md", "alpha"), ("old.png", "x"), ("sub/b.png", "x")]);
    let mut task = setup.start().await;
    task.check_all().await;
    setup.write("new.pdf", "x");
    setup.write("raw", "a\0b");
    std::fs::remove_file(setup.at("old.png")).unwrap();
    task.check(&["new.pdf", "raw", "old.png"]).await.unwrap();
    let expected = BTreeMap::from([(Skip::Format, 2), (Skip::NotText, 1)]);
    let folder = setup.folder().await;
    assert_eq!(folder.skipped, expected);
    let named = |path: &str| folder.skipped_examples.iter().any(|(at, _)| at == path);
    assert!(named("new.pdf") && named("raw") && !named("old.png"));
    // Also when nothing changes any more.
    task.check_all().await;
    task.check_all().await;
    assert_eq!(setup.folder().await.skipped, expected);
}

/// The system reports an edit for one name only, and macOS not even the
/// deletion of the last name.
#[tokio::test]
async fn a_file_that_had_two_names_is_looked_at() {
    let setup = Setup::new(&[("a.md", "alpha"), ("b.md", "beta")]);
    let mut task = setup.start().await;
    task.check_all().await;
    assert!(task.task.linked.is_empty());
    std::fs::hard_link(setup.at("a.md"), setup.at("c.md")).unwrap();
    task.check(&["c.md"]).await.unwrap();
    assert_eq!(
        task.task.linked,
        BTreeSet::from(["a.md", "c.md"].map(String::from))
    );
    task.check(&["a.md"]).await.unwrap();
    task.task.look_at_linked().await.unwrap();
    assert!(task.inbox.quiet());

    setup.write("c.md", "gamma");
    task.check(&["c.md"]).await.unwrap();
    task.task.look_at_linked().await.unwrap();
    assert_eq!(task.inbox.places(), BTreeSet::from(["a.md".to_owned()]));
    task.check(&["a.md"]).await.unwrap();
    assert_eq!(setup.found("alpha gamma").await, ["a.md:1-1", "c.md:1-1"]);

    std::fs::remove_file(setup.at("c.md")).unwrap();
    task.check(&["a.md", "c.md"]).await.unwrap();
    std::fs::remove_file(setup.at("a.md")).unwrap();
    task.task.look_at_linked().await.unwrap();
    assert_eq!(task.inbox.places(), BTreeSet::from(["a.md".to_owned()]));
    task.check(&["a.md"]).await.unwrap();
    assert_eq!(setup.found("gamma").await, Vec::<String>::new());
    assert!(task.task.linked.is_empty());
}

/// The look at files with several names may be the first to find the folder
/// gone.
#[tokio::test]
async fn a_folder_gone_while_linked_files_are_looked_at_is_checked() {
    let setup = Setup::new(&[("a.md", "alpha")]);
    std::fs::hard_link(setup.at("a.md"), setup.at("b.md")).unwrap();
    let mut task = setup.start().await;
    task.check_all().await;
    let path = setup.grant.path.clone().unwrap();
    std::fs::rename(&path, path.with_extension("away")).unwrap();
    task.task.look_at_linked().await.unwrap();
    assert_eq!(task.inbox.places(), BTreeSet::from([String::new()]));
    task.check_all().await;
    assert_eq!(setup.folder().await.state, FolderState::Unavailable);
    task.task.look_at_linked().await.unwrap();
    assert!(task.inbox.quiet());
}

#[tokio::test]
async fn a_file_that_is_no_text_is_opened_once_and_listed_as_skipped() {
    let setup = Setup::new(&[("data", "a\0b"), ("core.log", "\0\0\0")]);
    let mut task = setup.start().await;
    task.check_all().await;
    let folder = setup.folder().await;
    assert_eq!((folder.files, folder.passages), (0, 0));
    assert_eq!(folder.skipped, BTreeMap::from([(Skip::NotText, 2)]));
    assert_eq!(setup.found("data core").await, Vec::<String>::new());
    // It becomes text.
    setup.write("data", "words now");
    task.check(&["data"]).await.unwrap();
    assert_eq!(setup.found("words").await, ["data:1-1"]);
}

#[tokio::test]
async fn stopping_ends_a_check_and_the_next_start_finishes_it() {
    let files: Vec<(String, String)> = (0..200)
        .map(|n| (format!("{n}.md"), format!("word{n}")))
        .collect();
    let setup = Setup::new(&[]);
    for (path, text) in &files {
        setup.write(path, text);
    }
    let mut task = setup.start().await;
    task.stop.send_replace(true);
    task.check(&[""]).await.unwrap();
    assert!(setup.folder().await.files < 200);
    setup.start().await.check_all().await;
    assert_eq!(setup.folder().await.files, 200);
}

/// The counts are stored while files are read. Neither may wait for the other.
#[tokio::test]
async fn storing_the_counts_and_reading_files_do_not_block_each_other() {
    let setup = Setup::new(&[]);
    for n in 0..PROGRESS_FILES * 3 {
        setup.write(&format!("{n}.md"), &format!("word{n}"));
    }
    let mut task = setup.start().await;
    let check = tokio::time::timeout(Duration::from_secs(60), task.check_all());
    check.await.expect("the check ends");
    assert_eq!(setup.folder().await.files, 3 * PROGRESS_FILES as u64);
}

#[tokio::test]
async fn a_removed_folder_leaves_only_what_was_forgotten() {
    let setup = Setup::new(&[("a.md", "alpha text in here"), ("b.log", "beta\n")]);
    setup.start().await.check_all().await;
    let hit = setup.passage("alpha").await;
    let ctx = context(TENANT);
    suppress::forget(&*setup.storage, &ctx, &hit, false)
        .await
        .unwrap();
    remove_stored(&setup.storage, TENANT, setup.grant.id)
        .await
        .unwrap();
    assert_eq!(setup.storage.document_chunks.lock().await.len(), 1);
    // Added again, it still knows.
    setup.start().await.check_all().await;
    assert_eq!(setup.found("alpha beta").await, ["b.log:1-1"]);
}

#[test]
fn a_change_report_names_the_place_to_check() {
    let place = |path: &str| changed_place("/n".as_ref(), std::path::Path::new(path));
    assert_eq!(place("/n/a/b.md").as_deref(), Some("a/b.md"));
    assert_eq!(place("/n").as_deref(), Some(""));
    assert_eq!(place("/n/a/.gitignore").as_deref(), Some("a"));
    assert_eq!(place("/n/.fmemignore").as_deref(), Some(""));
    assert_eq!(place("/n/.git/index"), None);
    assert_eq!(place("/n/.git/.gitignore"), None);
    assert_eq!(place("/elsewhere"), None);
}

/// Through the tools a client calls.
#[tokio::test]
async fn the_tools_find_read_forget_and_restore_a_passage() {
    use serde_json::{Value, json};

    let setup = Setup::new(&[
        (
            "plan.md",
            "# Plan\n\nThe zeppelin leaves at noon.\n\n# Crew\n\nTwo pilots.",
        ),
        ("b.md", "beta"),
    ]);
    let mut task = setup.start().await;
    task.check_all().await;
    let (ctx, session) = (context(TENANT), crate::dispatch::SessionState::default());
    let call = async |name: &str, arguments: Value| {
        let params = json!({"name": name, "arguments": arguments});
        let reply =
            crate::dispatch::dispatch("tools/call", params, &*setup.storage, &ctx, &session)
                .await
                .unwrap();
        reply["structuredContent"].clone()
    };

    let found = call("search", json!({"query": "when does the zeppelin leave"})).await;
    let hit = &found["results"][0];
    assert_eq!(hit["location"]["file"], "plan.md", "{found}");
    assert_eq!(hit["location"]["lines"], "1-3");
    let id = hit["id"].clone();
    let item = call("get", json!({"id": id})).await;
    assert_eq!(item["item"]["title"], "plan.md");
    let around = call("chunk_ctx", json!({"chunk_id": id})).await;
    assert_eq!(around["chunks"][1]["content"], "# Crew\n\nTwo pilots.");
    let metrics = call("metrics", json!({})).await;
    assert_eq!(metrics["nodes"]["document_chunks"], 3, "passages only");
    let folders = call("folders", json!({})).await;
    assert_eq!(folders["folders"][0]["files"], 2);

    let proposed = call("forget", json!({"query": "zeppelin"})).await;
    let candidate = &proposed["candidates"][0];
    assert_eq!(candidate["object_type"], "folder_passage", "{proposed}");
    let confirm = json!({
        "forget_token": proposed["forget_token"], "selected_ids": [id], "confirm": true,
    });
    let done = call("forget", confirm).await;
    assert_eq!(
        done["forgotten"][0]["outcome"], "passage_forgotten",
        "{done}"
    );
    task.check_all().await;
    let found = call("search", json!({"query": "zeppelin"})).await;
    assert_eq!(found["results"], json!([]));

    assert_eq!(
        call("restore", json!({"entity_id": id})).await["restored"],
        true
    );
    task.check_all().await;
    assert_eq!(setup.found("zeppelin").await, ["plan.md:1-3"]);
}
