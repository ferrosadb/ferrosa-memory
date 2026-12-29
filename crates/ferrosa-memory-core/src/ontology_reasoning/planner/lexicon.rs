//! Read user-installed WordNet 3.0 files in place. Lemmas from another sense
//! are retrieval hints only. An antonym pointer applies to a specific word.
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufRead, BufReader, Seek, SeekFrom},
    path::Path,
};
#[derive(Default, Debug, Serialize)]
pub(super) struct Lexicon {
    pub synonyms: BTreeSet<String>,
    pub antonyms: BTreeSet<String>,
}
fn entry(r: &mut BufReader<File>, word: &str) -> std::io::Result<Option<String>> {
    let (mut lo, mut hi) = (0, r.get_ref().metadata()?.len());
    let mut line = String::new();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        r.seek(SeekFrom::Start(mid.saturating_sub(1)))?;
        if mid > 0 {
            r.skip_until(b'\n')?;
        }
        line.clear();
        if r.read_line(&mut line)? == 0 {
            hi = mid;
            continue;
        }
        let key = line.split(' ').next().unwrap_or_default();
        match key.cmp(word) {
            std::cmp::Ordering::Equal => return Ok(Some(line)),
            std::cmp::Ordering::Less => lo = r.stream_position()?,
            _ => hi = mid,
        }
    }
    Ok(None)
}

fn damaged(what: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("WordNet {what} is damaged"),
    )
}

/// Words of a synset and its antonym pointers.
type Synset = (Vec<String>, Vec<[String; 4]>);

fn synset(file: &mut BufReader<File>, offset: &str) -> std::io::Result<Synset> {
    let start = offset.parse().map_err(|_| damaged("synset offset"))?;
    file.seek(SeekFrom::Start(start))?;
    let mut line = String::new();
    file.read_line(&mut line)?;
    parse_synset(&line, offset).ok_or_else(|| damaged("synset"))
}

fn parse_synset(line: &str, offset: &str) -> Option<Synset> {
    let mut it = line.split_whitespace();
    if it.next()? != offset {
        return None;
    }
    let count = usize::from_str_radix(it.nth(2)?, 16).ok()?;
    let mut words = vec![];
    for _ in 0..count {
        words.push(
            it.next()?
                .split('(')
                .next()?
                .replace('_', " ")
                .to_lowercase(),
        );
        it.next()?;
    }
    let mut links = vec![];
    for _ in 0..it.next()?.parse::<usize>().ok()? {
        let ptr = [
            it.next()?.into(),
            it.next()?.into(),
            it.next()?.into(),
            it.next()?.into(),
        ];
        if ptr[0] == "!" {
            links.push(ptr);
        }
    }
    Some((words, links))
}

/// Offset of the preferred sense in an index line. Ambiguous senses can swamp
/// direct hits, so only that one is used, for discovery and never as an
/// assertion of equivalence.
fn first_sense(line: &str) -> Option<&str> {
    let count: usize = line.split_whitespace().nth(2)?.parse().ok()?;
    line.split_whitespace().rev().nth(count.checked_sub(1)?)
}

/// The words that an antonym pointer such as `0102` joins, counted from zero.
fn word_pair(pair: &str) -> Option<(usize, usize)> {
    let word = |at| {
        usize::from_str_radix(pair.get(at)?, 16)
            .ok()?
            .checked_sub(1)
    };
    Some((word(0..2)?, word(2..4)?))
}

impl Lexicon {
    fn expand(&mut self, r: &mut BufReader<File>, word: &str, line: &str) -> std::io::Result<()> {
        let offset = first_sense(line).ok_or_else(|| damaged("index entry"))?;
        let (words, links) = synset(r, offset)?;
        for w in &words {
            if w != word {
                self.synonyms.insert(w.clone());
            }
        }
        for [_, target, _, pair] in links {
            let (source, dest) = word_pair(&pair).ok_or_else(|| damaged("antonym"))?;
            if words.get(source).map(String::as_str) != Some(word) {
                continue;
            }
            let (opposite, _) = synset(r, &target)?;
            let opposite = opposite.get(dest).ok_or_else(|| damaged("antonym"))?;
            self.antonyms.insert(opposite.clone());
        }
        Ok(())
    }
    pub(super) fn read(root: &Path, terms: &BTreeSet<String>) -> std::io::Result<Self> {
        let mut out = Self::default();
        for pos in ["noun", "verb", "adj", "adv"] {
            let mut idx = BufReader::new(File::open(root.join(format!("index.{pos}")))?);
            let mut data = BufReader::new(File::open(root.join(format!("data.{pos}")))?);
            for term in terms {
                let mut root = term.as_str();
                let mut found = entry(&mut idx, root)?;
                if found.is_none() && matches!(pos, "noun" | "verb") {
                    for suffix in ["ies", "es", "s", "ed", "ing"] {
                        if let Some(stem) = term.strip_suffix(suffix).filter(|s| s.len() >= 3)
                            && let Some(line) = entry(&mut idx, stem)?
                        {
                            root = stem;
                            found = Some(line);
                            break;
                        }
                    }
                }
                if let Some(line) = found {
                    out.expand(&mut data, root, &line)?;
                }
            }
        }
        out.synonyms
            .retain(|x| !out.antonyms.contains(x) && !terms.contains(x));
        Ok(out)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lexical_pointer_is_word_specific() {
        let mut f = tempfile::tempfile().unwrap();
        use std::io::Write;
        let mut line = "00000000 00 a 02 bright 0 vivid 0 001 ! 00000100 a 0101 |".to_string();
        line.push_str(&" ".repeat(99 - line.len()));
        write!(f, "{line}\n00000100 00 a 01 dull 0 000 |\n").unwrap();
        let mut r = BufReader::new(f);
        for term in ["bright", "vivid"] {
            let mut lex = Lexicon::default();
            lex.expand(&mut r, term, "word a 1 0 1 1 00000000").unwrap();
            assert_eq!(lex.antonyms.contains("dull"), term == "bright");
            assert_eq!(lex.synonyms.len(), 1);
        }
        // A damaged file is an error, and not a word without synonyms.
        let mut lex = Lexicon::default();
        for line in ["word a", "word a 1 0 1 1 00000007"] {
            let error = lex.expand(&mut r, "bright", line).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{line}");
        }
    }
}
