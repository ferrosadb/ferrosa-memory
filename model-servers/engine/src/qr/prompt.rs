//! The prompt QRRanker was trained on, and which tokens each part became.
use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, fmt::Write, ops::Range};
use tokenizers::Tokenizer;

/// How a document follows its number in the prompt.
///
/// The model was trained on passages with a title: `[1] Title: text`. Its own
/// prompt code writes a passage without one as `[1] : text`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Style {
    /// Documents are plain text: `[1] : text`, the published prompt for a
    /// passage that has no title.
    #[default]
    Untitled,
    /// Documents already begin with a title, speaker or other label and a
    /// colon: `[1] Title: text`.
    Titled,
}

impl Style {
    fn separator(self) -> &'static str {
        match self {
            Self::Untitled => " : ",
            Self::Titled => " ",
        }
    }
}

/// The prompt, and the bytes its parts take.
pub(super) struct Prompt {
    pub text: String,
    documents: Vec<Range<usize>>,
    /// Where the query starts. It runs to the end.
    query: usize,
}

/// Token positions of the prompt's parts.
pub(super) struct Spans {
    pub documents: Vec<Range<usize>>,
    pub query: usize,
}

/// Lay out the documents and then the query.
///
/// Each part is normalized here, as the tokenizer would do it, so that byte
/// positions in the prompt are positions in what the tokens stand for.
pub(super) fn build(
    tokenizer: &Tokenizer,
    query: &str,
    documents: &[&str],
    style: Style,
) -> Result<Prompt> {
    let normalize = |text: &str| -> Result<String> {
        // Keep caller text from forming a control token.
        let text = text.replace("<|", "< |");
        let normal = tokenizers::pipeline::normalize_all(tokenizer.get_normalizers(), &text)
            .map_err(|e| anyhow::anyhow!("normalizing: {e}"))?;
        Ok(normal.into_owned())
    };
    let mut text = String::from("<|im_start|>user\nHere are some retrieved chunks:\n\n");
    let mut spans = Vec::with_capacity(documents.len());
    for (i, document) in documents.iter().enumerate() {
        write!(text, "[{}]", i + 1)?;
        let start = text.len();
        text.push_str(style.separator());
        text.push_str(&normalize(document.trim())?);
        spans.push(start..text.len());
        text.push_str("\n\n");
    }
    text.push_str("Use the retrieved chunks to answer the user's query.\n\nQuery: ");
    let start = text.len();
    text.push_str(&normalize(query)?);
    Ok(Prompt {
        text,
        documents: spans,
        query: start,
    })
}

impl Prompt {
    /// Find the parts among the prompt's tokens.
    pub(super) fn tokens(&self, tokenizer: &Tokenizer, ids: &[u32]) -> Result<Spans> {
        let offsets = offsets(tokenizer, ids)?;
        let end = offsets.last().map_or(0, |&(_, end)| end);
        ensure!(
            end == self.text.len(),
            "the tokens stand for {end} bytes of a {} byte prompt",
            self.text.len()
        );
        Ok(Spans {
            documents: self
                .documents
                .iter()
                .map(|span| cover(&offsets, span.clone()))
                .collect::<Result<_>>()?,
            query: cover(&offsets, self.query..self.query + 1)?.start,
        })
    }
}

/// The bytes each token stands for.
///
/// The tokenizer reports no offsets, but a byte-level token spells each byte
/// as one character. An added token is literal text.
fn offsets(tokenizer: &Tokenizer, ids: &[u32]) -> Result<Vec<(usize, usize)>> {
    let alphabet = alphabet();
    let added: HashSet<u32> = tokenizer
        .get_added_vocabulary()
        .get_added_tokens_decoder()
        .map(|(id, _)| id)
        .collect();
    let mut at = 0;
    ids.iter()
        .map(|&id| {
            let text = tokenizer
                .id_to_token(id)
                .with_context(|| format!("token {id} is not in the vocabulary"))?;
            let bytes = if added.contains(&id) {
                text.len()
            } else {
                ensure!(
                    text.chars().all(|c| alphabet.contains(&c)),
                    "token {id} is not a byte-level token"
                );
                text.chars().count()
            };
            at += bytes;
            Ok((at - bytes, at))
        })
        .collect()
}

/// The byte-level alphabet of GPT-2: printable bytes stand for themselves, the
/// others for U+0100 onwards, in order.
fn alphabet() -> HashSet<char> {
    let printable = |b: &u32| matches!(b, 33..=126 | 161..=172 | 174..=255);
    let others = (0..=255).filter(|b| !printable(b)).count() as u32;
    (0..=255)
        .filter(printable)
        .chain(256..256 + others)
        .filter_map(char::from_u32)
        .collect()
}

/// The tokens that together hold every byte of `span`.
fn cover(offsets: &[(usize, usize)], span: Range<usize>) -> Result<Range<usize>> {
    let first = offsets.partition_point(|&(_, end)| end <= span.start);
    let end = offsets.partition_point(|&(start, _)| start < span.end);
    ensure!(
        first < end && offsets[first].0 <= span.start && offsets[end - 1].1 >= span.end,
        "no tokens hold the prompt's bytes {span:?}"
    );
    Ok(first..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_span_covers_split_characters() {
        let offsets = [(0, 1), (1, 5), (1, 5), (5, 7), (7, 8)];
        assert_eq!(cover(&offsets, 1..7).unwrap(), 1..4);
        assert_eq!(cover(&offsets, 7..8).unwrap(), 4..5);
        assert!(cover(&offsets, 8..9).is_err());
    }

    #[test]
    fn the_alphabet_has_one_character_per_byte() {
        let alphabet = alphabet();
        assert_eq!(alphabet.len(), 256);
        // Itself, the space, the last control byte, the soft hyphen's stand-in.
        for c in ['!', '\u{ff}', '\u{100}', '\u{120}', '\u{143}'] {
            assert!(alphabet.contains(&c), "{c}");
        }
        for c in [' ', '\u{ad}', '\u{144}'] {
            assert!(!alphabet.contains(&c), "{c}");
        }
    }
}
