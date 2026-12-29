//! What a folder holds that is not read, and why.
//!
//! The list of folders shows it, so it has to follow every check, not only
//! those of the whole folder: a check of one place replaces what is known of
//! that place.

use std::collections::{BTreeMap, BTreeSet};

use super::super::select::{Kind, Skip};
use super::super::walk::{Found, Signature};
use super::within;

/// Skipped entries remembered by name. A skipped folder is one entry, so only
/// a folder of very many images or the like has more; the others are counted
/// until the next check of everything counts them again.
const REMEMBERED: usize = if cfg!(test) { 5 } else { 100_000 };
/// Entries shown for each reason.
const EXAMPLES: usize = 3;

/// The entries of one folder that are not read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Skips {
    entries: BTreeMap<String, Skip>,
    beyond: BTreeMap<Skip, u64>,
}

impl Skips {
    /// Returns whether that was not known.
    pub fn add(&mut self, path: String, reason: Skip) -> bool {
        if self.entries.len() < REMEMBERED || self.entries.contains_key(&path) {
            return self.entries.insert(path, reason) != Some(reason);
        }
        *self.beyond.entry(reason).or_default() += 1;
        true
    }

    /// Replace what is known of `places` with what a check of them `found`.
    /// Returns whether anything changed.
    pub fn replace(&mut self, places: &BTreeSet<String>, found: Self) -> bool {
        if places.contains("") {
            let changed = *self != found;
            *self = found;
            return changed;
        }
        let mut before = BTreeMap::new();
        for place in places {
            let gone: Vec<String> = under(&self.entries, place)
                .map(|(path, _)| path.clone())
                .collect();
            for path in gone {
                before.extend(self.entries.remove_entry(&path));
            }
        }
        let changed = before != found.entries || !found.beyond.is_empty();
        for (path, reason) in found.entries {
            self.add(path, reason);
        }
        for (reason, n) in found.beyond {
            *self.beyond.entry(reason).or_default() += n;
        }
        changed
    }

    /// How many entries are skipped for each reason, and some of them. Files
    /// in `not_text` are known by their rows.
    pub fn describe<'a>(
        &self,
        not_text: impl Iterator<Item = &'a String>,
    ) -> (BTreeMap<Skip, u64>, Vec<(String, Skip)>) {
        let (mut counts, mut examples) = (BTreeMap::new(), Vec::new());
        let not_text = not_text.map(|path| (path, Skip::NotText));
        let entries = self.entries.iter().map(|(path, reason)| (path, *reason));
        for (path, reason) in entries.chain(not_text) {
            let count: &mut u64 = counts.entry(reason).or_default();
            *count += 1;
            if *count <= EXAMPLES as u64 && reason != Skip::Hidden {
                examples.push((path.clone(), reason));
            }
        }
        for (reason, n) in &self.beyond {
            *counts.entry(*reason).or_default() += n;
        }
        (counts, examples)
    }
}

/// The entries of `map` at and below `place`.
pub(super) fn under<'a, T>(
    map: &'a BTreeMap<String, T>,
    place: &str,
) -> impl Iterator<Item = (&'a String, &'a T)> {
    // `0` is the character after `/`.
    let below = if place.is_empty() {
        map.range::<String, _>(..)
    } else {
        map.range(format!("{place}/")..format!("{place}0"))
    };
    map.get_key_value(place).into_iter().chain(below)
}

/// A file a check came across.
pub(super) struct Listed {
    pub path: String,
    pub signature: Signature,
    pub kind: Kind,
    pub linked: bool,
}

/// What a check found out besides the files.
#[derive(Default)]
pub(super) struct Tally {
    pub skips: Skips,
    /// Places whose files must be kept although they were not seen.
    unknown: Vec<String>,
    /// Skipped folders.
    pub excluded: BTreeSet<String>,
}

impl Tally {
    /// Note `found`, or return it if it is a file to read.
    pub fn file(&mut self, found: Found) -> Option<Listed> {
        match found {
            Found::File {
                path,
                signature,
                kind,
                linked,
            } => {
                return Some(Listed {
                    path,
                    signature,
                    kind,
                    linked,
                });
            }
            Found::Unread { path } => self.skip(path, Skip::Unreadable),
            Found::Skipped {
                path,
                reason,
                folder,
            } => {
                if folder && !reason.is_temporary() {
                    self.excluded.insert(path.clone());
                }
                self.skip(path, reason);
            }
        }
        None
    }

    pub fn skip(&mut self, path: String, reason: Skip) {
        if reason.is_temporary() {
            self.unknown.push(path.clone());
        }
        self.skips.add(path, reason);
    }

    pub fn keeps(&self, path: &str) -> bool {
        self.unknown.iter().any(|place| within(path, place))
    }

    /// Whether every file could be read.
    pub fn is_complete(&self) -> bool {
        self.unknown.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skips(entries: &[&str]) -> Skips {
        let mut skips = Skips::default();
        for path in entries {
            skips.add((*path).to_owned(), Skip::Format);
        }
        skips
    }

    fn count(skips: &Skips) -> u64 {
        skips.describe(std::iter::empty()).0.values().sum()
    }

    #[test]
    fn a_check_of_a_place_replaces_what_is_known_of_it() {
        let mut all = skips(&["a/x.png", "a.png", "a/y.png", "b.png"]);
        let place = BTreeSet::from(["a".to_owned()]);
        assert!(!all.replace(&place, skips(&["a/x.png", "a/y.png"])));
        assert!(all.replace(&place, skips(&["a/z.png"])));
        assert_eq!(all, skips(&["a.png", "a/z.png", "b.png"]));
        let everything = BTreeSet::from([String::new()]);
        assert!(!all.replace(&everything, all.clone()));
        assert!(all.replace(&everything, Skips::default()));
        assert_eq!(count(&all), 0);
    }

    #[test]
    fn many_entries_are_counted_and_a_few_shown() {
        let names: Vec<String> = (0..REMEMBERED + 3).map(|n| format!("{n}.png")).collect();
        let many = skips(&names.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(many.entries.len(), REMEMBERED);
        assert_eq!(count(&many), names.len() as u64);
        let data = "data".to_owned();
        let (counts, examples) = many.describe([&data].into_iter());
        assert_eq!(counts[&Skip::NotText], 1);
        assert_eq!(examples.len(), EXAMPLES + 1);
    }
}
