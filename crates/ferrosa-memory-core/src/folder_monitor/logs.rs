//! Reading a log in parts.
//!
//! A log may be larger than memory, and most of it never changes again. It is
//! cut into parts of [`PART_BYTES`] at line ends. A part with enough text after
//! it is *finished*: an append does not read it again.
//!
//! - **Context.** Each part is searched for secrets together with [`CONTEXT`]
//!   bytes on both sides, so that one lying across the cut is seen whole. That
//!   is also how much text has to follow before a part is finished.
//! - **Edits in finished parts.** [`Sealed::digest`] covers all of them. They
//!   are compared with it when the log changed without growing, when they are
//!   short (64 parts), and otherwise at the next full check.
//!   Until then only the first bytes and the last ones ([`Sealed::seam`]) are
//!   looked at, which tells a rotated log from one that was appended to. When
//!   anything differs the log is read from its start.
//! - **Steps.** One call does a bounded amount of work and says where to go on
//!   ([`Unfinished`]), so that a large log holds up neither other files nor a
//!   pause.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};

use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::import::{Imported, Wanted, unread};
use super::ledger::{Sealed, part_id};
use super::secrets;
use super::select::Kind;
use super::suppress::Forgotten;
use super::text::{self, Passage};
use super::walk::{Root, Signature};

/// How much of a log is one part. Tests that crash at every write use small
/// parts to have few of them.
pub const PART_BYTES: u64 = if cfg!(test) { 16 } else { 256 } * 1024;
/// How far a secret may reach over the end of a part and still be recognized.
pub const CONTEXT: u64 = PART_BYTES / 32;
/// Parts stored in one step.
pub const STEP_PARTS: u32 = 4;
/// Finished parts of up to this much text are compared after every change.
const COMPARE_AT_ONCE: u64 = 64 * PART_BYTES;
/// Parts compared in one step, which needs no database and is fast.
const STEP_COMPARED: u32 = 256;
const SEAM_BYTES: u64 = 512;

/// A place between two parts of a log and the digest of everything before it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Mark {
    parts: u32,
    bytes: u64,
    digest: String,
}

impl Mark {
    fn of(sealed: &Sealed) -> Self {
        Self {
            parts: sealed.parts,
            bytes: sealed.bytes,
            digest: sealed.digest.clone(),
        }
    }

    /// The place after `part`. The digest of a part includes the one before,
    /// so that it can go on where an earlier run stopped.
    fn after(&self, part: &[u8]) -> Self {
        let mut hash = Sha256::new();
        hash.update(self.digest.as_bytes());
        hash.update(part);
        Self {
            parts: self.parts + 1,
            bytes: self.bytes + part.len() as u64,
            digest: hex::encode(hash.finalize()),
        }
    }
}

/// Finished parts being compared with the file.
#[derive(Debug, Clone, Default)]
struct Comparison {
    /// Up to here they are the same.
    at: Mark,
    /// The log grew meanwhile, so it has to be compared once more.
    again: bool,
}

/// A log that was not read to its end yet.
#[derive(Debug, Clone)]
pub struct Unfinished {
    pub file: Wanted,
    /// The log as it was when the last step began.
    seen: Signature,
    sealed: Sealed,
    comparing: Option<Comparison>,
}

impl Unfinished {
    /// The log `file`, which was `seen` and cut into `sealed` before.
    pub(super) fn new(file: Wanted, seen: Signature, sealed: Option<Sealed>) -> Self {
        let sealed = sealed.filter(|_| !file.whole).unwrap_or_default();
        Self {
            comparing: (file.compare && sealed.parts > 0).then(Comparison::default),
            file,
            seen,
            sealed,
        }
    }
}

/// An open log and how far it has been read.
pub(super) struct LogReader {
    log: File,
    pub signature: Signature,
    pub sealed: Sealed,
    comparing: Option<Comparison>,
}

/// One part of a log, cut into passages.
pub(super) struct Part {
    pub number: u32,
    pub passages: Vec<Passage>,
    pub redacted: u32,
    /// It will not change any more.
    pub finished: bool,
    lines: u32,
    end: Mark,
    seam: String,
}

impl LogReader {
    /// Open the log to go on where `from` stands, or at its start when it is
    /// not the log that was read.
    pub fn open(root: &Root, from: Unfinished) -> Result<Self, Imported> {
        let (mut log, signature) = root.open_file(&from.file.path).map_err(|e| unread(&e))?;
        let (mut sealed, mut comparing) = (from.sealed, from.comparing);
        if signature != from.seen && sealed.parts > 0 {
            let grew = signature.size > from.seen.size;
            if sealed.bytes > signature.size
                || seam(&mut log, sealed.bytes).map_err(|e| unread(&e))? != sealed.seam
            {
                (sealed, comparing) = (Sealed::default(), None);
            } else if !grew || sealed.bytes <= COMPARE_AT_ONCE {
                comparing = Some(Comparison::default());
            } else if let Some(comparing) = &mut comparing {
                comparing.again |= comparing.at.parts > 0;
            } else {
                sealed.unverified = true;
            }
        }
        Ok(Self {
            log,
            signature,
            sealed,
            comparing,
        })
    }

    /// Compare the next finished parts, if any are left to compare. When one
    /// differs, reading starts over. Returns whether to go on with reading.
    pub fn compare(&mut self) -> std::io::Result<bool> {
        let Some(mut comparing) = self.comparing.take() else {
            return Ok(true);
        };
        let end = Mark::of(&self.sealed);
        for _ in 0..STEP_COMPARED {
            if comparing.at.parts == end.parts {
                break;
            }
            let window = self.read(comparing.at.bytes, PART_BYTES)?;
            comparing.at = comparing.at.after(&window[..part_end(&window)]);
        }
        if comparing.at.parts < end.parts {
            // Said in the database too, in case this run does not get to the end.
            self.sealed.unverified = true;
            self.comparing = Some(comparing);
            return Ok(false);
        }
        if comparing.at == end {
            self.sealed.unverified = comparing.again;
        } else {
            self.sealed = Sealed::default();
        }
        Ok(true)
    }

    /// Where to go on, for the next step on `file`.
    pub fn rest(self, file: Wanted) -> Unfinished {
        Unfinished {
            file: Wanted {
                whole: false,
                compare: false,
                ..file
            },
            seen: self.signature,
            sealed: self.sealed,
            comparing: self.comparing,
        }
    }

    fn read(&mut self, at: u64, length: u64) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.log.seek(SeekFrom::Start(at))?;
        (&self.log).take(length).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Read and cut the part after the finished ones; `None` when the log does
    /// not hold text.
    pub fn read_part(
        &mut self,
        file: Uuid,
        forgotten: &Forgotten,
    ) -> std::io::Result<Option<Part>> {
        let start = Mark::of(&self.sealed);
        let before = start.bytes.min(CONTEXT);
        let bytes = self.read(start.bytes - before, before + PART_BYTES + CONTEXT + 1)?;
        let before = usize::try_from(before).unwrap_or(usize::MAX);
        let (before, rest) = bytes.split_at(before.min(bytes.len()));
        let finished = rest.len() as u64 > PART_BYTES + CONTEXT;
        let window = usize::try_from(PART_BYTES).unwrap_or(usize::MAX);
        let end = if finished {
            part_end(&rest[..window])
        } else {
            rest.len()
        };
        let (part, after) = rest.split_at(end);
        if start.parts == 0 && part[..part.len().min(8192)].contains(&0) {
            return Ok(None);
        }
        let mut text = readable(before);
        let from = text.len();
        text.push_str(&readable(part));
        let to = text.len();
        text.push_str(&readable(after));
        let (text, redacted) = secrets::redact_part(&text, from..to, Kind::Log);
        let id = part_id(file, start.parts);
        let first_line = self.sealed.lines + 1;
        let end = start.after(part);
        Ok(Some(Part {
            number: start.parts,
            passages: text::cut(&text, Kind::Log, id, first_line, &forgotten.units),
            redacted,
            finished,
            lines: u32::try_from(part.iter().filter(|b| **b == b'\n').count()).unwrap_or(u32::MAX),
            seam: seam(&mut self.log, end.bytes)?,
            end,
        }))
    }

    /// Go on after `part`, which is stored as this many `passages`.
    pub fn finish(&mut self, part: Part, passages: u64) {
        let sealed = &mut self.sealed;
        sealed.parts = part.end.parts;
        sealed.bytes = part.end.bytes;
        sealed.digest = part.end.digest;
        sealed.seam = part.seam;
        sealed.lines = sealed.lines.saturating_add(part.lines);
        sealed.passages += passages;
        sealed.redacted += part.redacted;
    }
}

/// Logs do hold a torn character or a hole now and then; that must not hide
/// the rest.
fn readable(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace('\0', "")
        .replace("\r\n", "\n")
}

/// Where the part that begins `window` ends: after its last line, or, when it
/// is one long line, after a word in its second half, so that the word is found.
/// Without one it ends before its last character, which may not be all there.
fn part_end(window: &[u8]) -> usize {
    let line = window.iter().rposition(|b| *b == b'\n').map(|at| at + 1);
    let word = || {
        let last = window.iter().rposition(u8::is_ascii_whitespace);
        last.filter(|at| *at >= window.len() / 2).map(|at| at + 1)
    };
    let character = || window.iter().rposition(|b| b & 0xC0 != 0x80);
    line.or_else(word)
        .or_else(character)
        .filter(|end| *end > 0)
        .unwrap_or(window.len())
}

/// Hash of the first bytes and of those before `end`; empty at the start of the
/// file.
fn seam(log: &mut File, end: u64) -> std::io::Result<String> {
    if end == 0 {
        return Ok(String::new());
    }
    let mut bytes = Vec::new();
    for start in [0, end.saturating_sub(SEAM_BYTES)] {
        log.seek(SeekFrom::Start(start))?;
        log.take(SEAM_BYTES.min(end)).read_to_end(&mut bytes)?;
    }
    Ok(hex::encode(Sha256::digest(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Log(tempfile::TempDir);

    impl Log {
        fn new(text: &str) -> Self {
            let log = Self(tempfile::tempdir().unwrap());
            log.write(text);
            log
        }

        fn write(&self, text: &str) {
            std::fs::write(self.0.path().join("a.log"), text).unwrap();
        }

        fn open(&self, from: Unfinished) -> LogReader {
            let root = Root::open(&self.0.path().canonicalize().unwrap()).unwrap();
            LogReader::open(&root, from).unwrap()
        }

        /// Read all of it. Returns the text of the parts and the last state.
        fn read(&self) -> (Vec<String>, LogReader) {
            let mut log = self.open(Unfinished::new(wanted(), Signature::default(), None));
            let mut parts = Vec::new();
            loop {
                let part = log.read_part(Uuid::nil(), &Forgotten::default());
                let part = part.unwrap().unwrap();
                parts.push(part.passages.iter().map(|p| p.text.as_str()).collect());
                if !part.finished {
                    return (parts, log);
                }
                let passages = part.passages.len() as u64;
                log.finish(part, passages);
            }
        }
    }

    fn wanted() -> Wanted {
        Wanted {
            path: "a.log".into(),
            kind: Kind::Log,
            known: None,
            whole: false,
            compare: false,
        }
    }

    fn part_bytes() -> usize {
        usize::try_from(PART_BYTES).unwrap()
    }

    /// A secret at every place around the end of a part, in one long line.
    #[test]
    fn a_secret_across_the_end_of_a_part_is_removed() {
        let secret = "correcthorse99";
        for back in 0..40 {
            let field = format!("{{\"password\":\"{secret}\"}}");
            let filler = "é".repeat((part_bytes() - back) / 2);
            let text = format!("{filler}{field}{}\n", "y ".repeat(part_bytes()));
            let (parts, log) = Log::new(&text).read();
            assert!(parts.len() > 1);
            let all = parts.concat();
            for piece in [&secret[..5], &secret[5..]] {
                assert!(!all.contains(piece), "{piece} is left at {back}");
            }
            assert_eq!(log.sealed.redacted, 1, "at {back}");
            assert_eq!(all.matches('é').count(), filler.chars().count());
            assert!(!all.contains('\u{fffd}'), "a character was cut at {back}");
        }
    }

    #[test]
    fn an_edit_in_a_finished_part_is_noticed() {
        let text: String = (0..3 * part_bytes() / 10)
            .map(|n| format!("line {n:>4}\n"))
            .collect();
        let log = Log::new(&text);
        let (parts, read) = log.read();
        assert_eq!(parts.concat().replace('\n', ""), text.replace('\n', ""));
        let (seen, sealed) = (read.signature, read.sealed);
        assert!(sealed.parts >= 2);
        let open = |seen| {
            let mut log = log.open(Unfinished::new(wanted(), seen, Some(sealed.clone())));
            assert!(log.compare().unwrap());
            log.sealed
        };
        assert_eq!(open(seen), sealed);
        // Appended.
        log.write(&format!("{text}more\n"));
        assert_eq!(open(seen), sealed);
        // The same length, and not where the seam looks.
        let edited = text.replacen("line  200", "LINE  200", 1);
        assert_ne!(edited, text);
        for edited in [edited.clone(), format!("{edited}more\n")] {
            log.write(&edited);
            assert_eq!(open(seen), Sealed::default());
        }
    }

    /// A log too long to compare after every change says that it was not.
    #[test]
    fn a_long_log_that_grew_is_compared_when_asked() {
        let line = "a line of the log that is not very long\n";
        let lines = usize::try_from(COMPARE_AT_ONCE + 4 * PART_BYTES).unwrap() / line.len();
        let text = line.repeat(lines);
        let log = Log::new(&text);
        let (_, read) = log.read();
        assert!(read.sealed.bytes > COMPARE_AT_ONCE);
        // Not in the first bytes, nor in the last.
        let (first, rest) = text.split_at(100 * line.len());
        let edited = format!("{first}{}{line}", rest.replacen("very", "VERY", 1));
        log.write(&edited);

        let from = Unfinished::new(wanted(), read.signature, Some(read.sealed.clone()));
        let mut grown = log.open(from);
        assert!(grown.compare().unwrap());
        assert!(grown.sealed.unverified);
        assert_eq!(grown.sealed.bytes, read.sealed.bytes);

        let asked = Wanted {
            compare: true,
            ..wanted()
        };
        let from = Unfinished::new(asked, grown.signature, Some(grown.sealed));
        let mut compared = log.open(from);
        assert!(compared.compare().unwrap());
        assert_eq!(compared.sealed, Sealed::default());
    }

    #[test]
    fn a_part_ends_at_a_line_a_word_or_between_characters() {
        assert_eq!(part_end(b"ab\ncd"), 3);
        assert_eq!(part_end("abé".as_bytes()), 2);
        assert_eq!(part_end(&"abé".as_bytes()[..3]), 2);
        assert_eq!(part_end(b"\x80\x80"), 2);
        assert_eq!(part_end(b"ab cd ef"), 6);
        assert_eq!(
            part_end(b"a bcdefgh"),
            8,
            "a word at the start leaves a tiny part"
        );
        assert_eq!(part_end(b"a"), 1);
        assert_eq!(part_end(b""), 0);
    }
}
