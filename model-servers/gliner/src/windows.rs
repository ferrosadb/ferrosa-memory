//! What the model reads at once, counted in its own tokens.
//!
//! Memory grows with the square of the tokens in one window, and the words of
//! a window say little about them: a word of a base64 dump has 50. So every
//! limit here is in tokens. Text in ordinary words keeps the windows GLiNER
//! uses, 384 words that overlap by 64, because those have far fewer tokens than
//! the limit.
use crate::extract::Range;
use anyhow::{Context, Result, anyhow};
use gliner25_rs::chunker::Chunk;
use gliner25_rs::{BoundaryOutput, Mention, ProcessedRecord, SchemaTask, SchemaTransformer};
use model_http::Failure;
use std::borrow::Cow;
use std::path::Path;
use tokenizers::Tokenizer;

/// One window with its labels, for GLiNER2.5.
const WINDOW_TOKENS: usize = 1536;
/// Labels that leave less than this to the text are refused.
const LEAST_TEXT_TOKENS: usize = 512;
/// All windows of one request. This bounds the time and not the memory.
const REQUEST_TOKENS: usize = 64 << 10;
const WINDOW_WORDS: usize = 384;
const OVERLAP_WORDS: usize = 64;
/// A longer run without a space or punctuation is no word. Scripts that are
/// written without spaces are read token by token instead. That much ASCII, by
/// itself or in such a run, is data, such as a key or a dump, and the reply says
/// that it was not read: by token, it is full of names that are not there.
const RUN_TOKENS: usize = 256;

/// GLiNER2 reads the text at once, and its memory also grows with the words.
/// Both are bounded by this, since a word has at least one token. With 2048 the
/// server passed 6 GB after two requests.
const WHOLE_TOKENS: usize = 1536;

/// The model's tokenizer, to count before inference.
pub struct Reader {
    tokenizer: Tokenizer,
    transformer: SchemaTransformer,
}

/// A word and its number of tokens.
#[derive(Debug, Clone, Copy)]
struct Word {
    start: usize,
    end: usize,
    tokens: usize,
}

/// A stretch of the text that is read at once.
#[derive(Debug)]
pub struct Window {
    pub chunk: Chunk,
    /// The token limit ended it, and not the number of words or the text.
    cut: bool,
}

/// A text as the model reads it.
pub struct Plan<'a> {
    pub text: Cow<'a, str>,
    pub windows: Vec<Window>,
    /// What is in no window, in the original text.
    pub unread: Vec<Range>,
    /// Where `text` has a space that the original does not, ascending.
    spaces: Vec<usize>,
}

impl Reader {
    /// Read `tokenizer.json` in `dir`.
    ///
    /// # Errors
    ///
    /// The file cannot be read.
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("tokenizer.json");
        let tokenizer = tokenizers::from_file(&path)
            .map_err(|error| anyhow!("{error}"))
            .with_context(|| path.display().to_string())?;
        Self::new(tokenizer)
    }

    fn new(tokenizer: Tokenizer) -> Result<Self> {
        let transformer = SchemaTransformer::new(tokenizer.clone())?;
        Ok(Self {
            tokenizer,
            transformer,
        })
    }

    /// Refuse a text that is too long to read at once.
    ///
    /// # Errors
    ///
    /// [`Failure::too_large`] says by how much.
    pub fn check_whole(&self, text: &str, tasks: &[SchemaTask]) -> Result<(), Failure> {
        let tokens = self.record(text, tasks)?.input_ids.len();
        if tokens > WHOLE_TOKENS {
            return Err(Failure::too_large(format!(
                "the text needs {tokens} tokens with its labels and the limit is {WHOLE_TOKENS}"
            )));
        }
        Ok(())
    }

    /// Cut a text into windows that are within the token limit, labels
    /// included.
    ///
    /// # Errors
    ///
    /// [`Failure::too_large`] when the labels leave no room for text, or all
    /// windows together are too much work.
    pub fn plan<'a>(&self, text: &'a str, tasks: &[SchemaTask]) -> Result<Plan<'a>, Failure> {
        let labels = self.record("", tasks)?.input_ids.len();
        let most = WINDOW_TOKENS - LEAST_TEXT_TOKENS;
        if labels > most {
            return Err(Failure::too_large(format!(
                "labels, relation names and roles need {labels} tokens and the limit is {most}"
            )));
        }
        let mut record = self.record(text, &[])?;
        let (mut text, mut spaces) = (Cow::Borrowed(text), Vec::new());
        let (loose, added) = self.loosen(&text, &record);
        if !added.is_empty() {
            record = self.record(&loose, &[])?;
            (text, spaces) = (Cow::Owned(loose), added);
        }
        let words: Vec<_> = words(&record).collect();
        let (windows, tokens) = cut(&words, WINDOW_TOKENS - labels);
        let total = tokens + windows.len() * labels;
        if total > REQUEST_TOKENS {
            let count = windows.len();
            return Err(Failure::too_large(format!(
                "the text needs {total} tokens in {count} windows with its labels; \
                 the limit is {REQUEST_TOKENS}"
            )));
        }
        let mut plan = Plan {
            text,
            windows,
            unread: Vec::new(),
            spaces,
        };
        let unread = words.iter().filter(|word| word.tokens > RUN_TOKENS);
        plan.unread = unread
            .map(|word| Range {
                start: plan.original(word.start),
                end: plan.original(word.end),
            })
            .collect();
        Ok(plan)
    }

    fn record(&self, text: &str, tasks: &[SchemaTask]) -> Result<ProcessedRecord, Failure> {
        let record = self.transformer.transform(text, tasks);
        record.map_err(|error| Failure::model("GLiNER could not tokenize", format!("{error:#}")))
    }

    /// The text with a space between the tokens of every long run that is not
    /// ASCII, and where those spaces are. The model gives spans in whole words,
    /// so a run that is one word could only be found as a whole.
    fn loosen(&self, text: &str, record: &ProcessedRecord) -> (String, Vec<usize>) {
        let mut loose = String::with_capacity(text.len() * 2);
        let mut spaces = Vec::new();
        let mut copied = 0;
        let maps = record.word_to_token_maps.iter();
        for (&(first, last), &(start, end)) in maps.zip(&record.word_to_char_maps) {
            if last - first <= RUN_TOKENS || text[start..end].is_ascii() {
                continue;
            }
            let ids = record.input_ids[first..last].iter();
            let tokens = ids
                .filter_map(|&id| self.tokenizer.id_to_token(u32::try_from(id).ok()?))
                .map(|token| token.trim_start_matches('▁').to_owned());
            for at in token_starts(&text[start..end], tokens) {
                loose.push_str(&text[copied..start + at]);
                copied = start + at;
                spaces.push(loose.len());
                loose.push(' ');
            }
        }
        loose.push_str(&text[copied..]);
        (loose, spaces)
    }
}

impl Plan<'_> {
    /// The byte offset in the original text for one in [`Plan::text`].
    pub fn original(&self, at: usize) -> usize {
        at - self.spaces.partition_point(|&space| space < at)
    }

    /// Drop a span that one window saw cut off and its neighbor saw whole.
    /// Merging would keep the one with the higher score.
    pub fn drop_cut_spans(&self, parts: &mut [BoundaryOutput]) {
        for at in 1..parts.len().min(self.windows.len()) {
            if !self.windows[at - 1].cut {
                continue;
            }
            let (before, after) = parts.split_at_mut(at);
            let (before, after) = (&mut before[at - 1].mentions, &mut after[0].mentions);
            let end = self.windows[at - 1].chunk.word_end;
            let start = self.windows[at].chunk.word_start;
            before.retain(|m| m.word_end != end || !after.iter().any(|n| extends(n, m)));
            after.retain(|n| n.word_start != start || !before.iter().any(|m| extends(m, n)));
        }
    }
}

/// Whether `long` is the same find as `short` with more words.
fn extends(long: &Mention, short: &Mention) -> bool {
    let words = |m: &Mention| m.word_end - m.word_start;
    (&long.task, &long.field) == (&short.task, &short.field)
        && long.word_start <= short.word_start
        && long.word_end >= short.word_end
        && words(long) > words(short)
}

fn words(record: &ProcessedRecord) -> impl Iterator<Item = Word> {
    let maps = record.word_to_token_maps.iter();
    maps.zip(&record.word_to_char_maps)
        .map(|(&(first, last), &(start, end))| Word {
            start,
            end,
            tokens: last - first,
        })
}

/// Every word that is read fits a window.
const _: () = assert!(RUN_TOKENS <= LEAST_TEXT_TOKENS);

/// Windows of at most `room` tokens, and the tokens of all of them. A word over
/// [`RUN_TOKENS`] is in none, and no window reaches across it.
fn cut(words: &[Word], room: usize) -> (Vec<Window>, usize) {
    let (mut windows, mut total) = (Vec::new(), 0);
    let mut start = 0;
    while start < words.len() {
        let rest = words[start..].iter();
        let read = rest.take_while(|word| word.tokens <= RUN_TOKENS);
        let end = start + fitting(read, WINDOW_WORDS, room);
        if end == start {
            start += 1;
            continue;
        }
        total += words[start..end].iter().map(|w| w.tokens).sum::<usize>();
        let chunk = Chunk {
            byte_start: words[start].start,
            byte_end: words[end - 1].end,
            word_start: start,
            word_end: end,
        };
        let last = words.get(end).is_none_or(|next| next.tokens > RUN_TOKENS);
        let cut = !last && end - start < WINDOW_WORDS;
        windows.push(Window { chunk, cut });
        let again = words[start + 1..end].iter().rev();
        start = match last {
            true => end,
            false => end - fitting(again, OVERLAP_WORDS, room / 4),
        };
    }
    (windows, total)
}

/// How many of `words` stay within both limits.
fn fitting<'a>(words: impl Iterator<Item = &'a Word>, most: usize, room: usize) -> usize {
    let mut tokens = 0;
    let fits = |word: &&Word| {
        tokens += word.tokens;
        tokens <= room
    };
    words.take(most).take_while(fits).count()
}

/// Where the tokens after the first begin in `run`. `tokens` are lower-cased,
/// and some characters are rewritten in them. Characters that no token matches
/// stand alone. ASCII is not taken apart: it is a word, or data.
fn token_starts(run: &str, tokens: impl Iterator<Item = String>) -> Vec<usize> {
    /// How far to look for a token when it is not the next one.
    const AHEAD: usize = 64;
    let chars: Vec<(usize, String)> = run
        .char_indices()
        .map(|(at, c)| (at, c.to_lowercase().collect()))
        .collect();
    let length = |from: usize, token: &str| {
        let mut rest = token;
        for (count, (_, c)) in chars[from..].iter().enumerate() {
            if rest.is_empty() {
                return Some(count);
            }
            rest = rest.strip_prefix(c.as_str())?;
        }
        rest.is_empty().then_some(chars.len() - from)
    };
    let mut starts = Vec::new();
    let mut next = 0;
    for token in tokens.filter(|token| !token.is_empty()) {
        let last = chars.len().min(next + AHEAD);
        let found = (next..last).find_map(|from| Some((from, length(from, &token)?)));
        if let Some((from, count)) = found {
            starts.extend(next..=from);
            next = from + count;
        }
    }
    starts.extend(next..chars.len());
    let inside = starts.into_iter().filter(|start| *start > 0);
    let inside = inside.map(|start| chars[start].0);
    let ascii = |at: usize| run.as_bytes()[at].is_ascii();
    inside.filter(|at| !(ascii(at - 1) && ascii(*at))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gliner25_rs::Chunker;
    use serde_json::json;

    /// Every character is a token, except for a few whole words.
    fn reader() -> Reader {
        let ascii = (' '..='~').map(String::from);
        let known = [
            "▁", "北京", "上海", "我", "在", "▁kim", "▁went", "▁to", "▁oslo",
        ];
        let pieces = ascii.chain(known.map(String::from)).map(|piece| {
            let score = -(1.0 / f64::from(u32::try_from(piece.len()).unwrap()));
            json!([piece, score])
        });
        let vocab: Vec<_> = std::iter::once(json!(["<unk>", 0.0]))
            .chain(pieces)
            .collect();
        let spaces = json!({"type": "Metaspace", "replacement": "▁", "prepend_scheme": "always",
            "split": true});
        let file = json!({"version": "1.0", "truncation": null, "padding": null,
            "added_tokens": [], "normalizer": null, "pre_tokenizer": spaces,
            "post_processor": null, "decoder": spaces,
            "model": {"type": "Unigram", "unk_id": 0, "vocab": vocab, "byte_fallback": false}});
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tokenizer.json"), file.to_string()).unwrap();
        Reader::open(dir.path()).unwrap()
    }

    fn labels(count: usize) -> Vec<SchemaTask> {
        let names = (0..count).map(|at| format!("label {at}")).collect();
        vec![SchemaTask::Entities(names)]
    }

    #[test]
    fn no_window_is_over_the_token_limit() {
        let reader = reader();
        let texts = [
            "ab cd ".repeat(1500),
            format!("{} ", "x".repeat(80)).repeat(120),
            format!("{} ", "x".repeat(RUN_TOKENS - 1)).repeat(40),
            format!("a {} b ", "x".repeat(900)).repeat(20),
            "我在北京".repeat(2000),
            "a+/".repeat(1500),
        ];
        for text in &texts {
            for tasks in [labels(1), labels(64)] {
                let plan = reader.plan(text, &tasks).unwrap();
                let mut read = 0;
                for window in &plan.windows {
                    let slice = window.chunk.slice(&plan.text);
                    let tokens = reader.record(slice, &tasks).unwrap().input_ids.len();
                    assert!(tokens <= WINDOW_TOKENS, "{tokens}");
                    assert!(window.chunk.word_start <= read, "a gap before {read}");
                    assert!(window.chunk.word_end > read, "no progress at {read}");
                    // The next word may be one that is not read.
                    read = window.chunk.word_end + usize::from(!plan.unread.is_empty());
                }
            }
        }
    }

    #[test]
    fn plain_text_keeps_the_usual_windows() {
        let text = " Kim went to Oslo.".repeat(200);
        let plan = reader().plan(&text, &labels(2)).unwrap();
        let chunks: Vec<_> = plan.windows.into_iter().map(|w| w.chunk).collect();
        assert!(chunks.len() > 2);
        assert_eq!(chunks, Chunker::default().split(&text).unwrap());
        assert_eq!(plan.text, text);
        assert!(plan.unread.is_empty());
    }

    #[test]
    fn a_long_run_is_read_by_token_and_keeps_its_offsets() {
        // The tokenizer does not know "é", "😀" and "İ".
        let text = format!("Zoé😀 {} İé", "我在北京é上海".repeat(60));
        let plan = reader().plan(&text, &labels(1)).unwrap();
        let pieces: Vec<_> = plan.text.split(' ').collect();
        assert_eq!(
            pieces[..8],
            ["Zoé😀", "我", "在", "北京", "é", "上海", "我", "在"]
        );
        let mut at = 0;
        for piece in pieces {
            let (start, end) = (plan.original(at), plan.original(at + piece.len()));
            assert_eq!(&text[start..end], piece);
            at += piece.len() + 1;
        }
    }

    #[test]
    fn a_run_of_data_is_reported_as_unread() {
        let data = "0f".repeat(400);
        let text = format!("é Kim {data} Oslo");
        let plan = reader().plan(&text, &labels(1)).unwrap();
        let slices: Vec<_> = plan.windows.iter().map(|w| w.chunk.slice(&text)).collect();
        assert_eq!(slices, ["é Kim", "Oslo"]);
        assert_eq!(plan.unread.len(), 1);
        assert_eq!(&text[plan.unread[0].start..plan.unread[0].end], data);
    }

    #[test]
    fn data_next_to_another_script_is_unread_too() {
        let data = "0f".repeat(400);
        let text = format!("é{data}北京Kim2在上海");
        let plan = reader().plan(&text, &labels(1)).unwrap();
        let windows = plan.windows.iter();
        let slices: Vec<_> = windows.map(|w| w.chunk.slice(&plan.text)).collect();
        assert_eq!(slices, ["é", "北京 Kim2 在 上海"]);
        assert_eq!(plan.unread.len(), 1);
        assert_eq!(&text[plan.unread[0].start..plan.unread[0].end], data);
    }

    #[test]
    fn too_much_work_is_refused_with_the_numbers() {
        let reader = reader();
        let refused = |failure: Failure| assert_eq!(failure.status().as_u16(), 413);
        refused(reader.plan("a", &labels(200)).err().unwrap());
        refused(
            reader
                .plan(&"+".repeat(32 << 10), &labels(1))
                .err()
                .unwrap(),
        );
        let whole = |words: usize| reader.check_whole(&"a ".repeat(words), &labels(1));
        assert!(whole(WHOLE_TOKENS / 2 - 50).is_ok());
        refused(whole(WHOLE_TOKENS / 2).unwrap_err());
    }

    #[test]
    fn a_name_cut_by_a_window_loses_to_the_whole_one() {
        // 70 tokens a word: the token limit ends the windows.
        let text = format!("{} ", "x".repeat(69)).repeat(60);
        let plan = reader().plan(&text, &labels(1)).unwrap();
        let (end, start) = (
            plan.windows[0].chunk.word_end,
            plan.windows[1].chunk.word_start,
        );
        assert!(start < end && plan.windows[0].cut);
        let span = |field: &str, words: std::ops::Range<usize>, score| Mention {
            task: "entities".into(),
            field: field.into(),
            text: String::new(),
            score,
            char_start: words.start,
            char_end: words.end,
            word_start: words.start,
            word_end: words.end,
            query_id: 0,
        };
        let part = |mentions| BoundaryOutput {
            mentions,
            ..Default::default()
        };
        let mut parts = [
            part(vec![
                span("person", end - 1..end, 0.9),
                span("place", end - 1..end, 0.9),
            ]),
            part(vec![span("person", end - 1..end + 1, 0.5)]),
        ];
        plan.drop_cut_spans(&mut parts);
        let left = |part: &BoundaryOutput| -> Vec<_> {
            part.mentions
                .iter()
                .map(|m| (m.field.clone(), m.score))
                .collect()
        };
        assert_eq!(left(&parts[0]), [("place".to_owned(), 0.9)]);
        assert_eq!(left(&parts[1]), [("person".to_owned(), 0.5)]);
    }
}
