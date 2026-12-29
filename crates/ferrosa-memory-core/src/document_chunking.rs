//! Semantic Markdown document chunking.
//!
//! The chunker keeps stable Markdown block boundaries where possible and
//! records enough linkage metadata for storage layers to persist temporal
//! prev/next relationships later.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentChunkConfig {
    pub max_chars: usize,
    pub overlap_chars: usize,
}

impl Default for DocumentChunkConfig {
    fn default() -> Self {
        Self {
            max_chars: 2_000,
            overlap_chars: 200,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentChunk {
    pub ordinal: usize,
    pub text: String,
    pub bm25_text: String,
    pub semantic_kind: SemanticChunkKind,
    pub section_path: Vec<String>,
    pub prev_ordinal: Option<usize>,
    pub next_ordinal: Option<usize>,
    pub has_leading_overlap: bool,
    pub has_trailing_overlap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticChunkKind {
    Heading,
    Paragraph,
    List,
    CodeFence,
    Mixed,
}

#[derive(Debug, Clone)]
struct MarkdownBlock {
    kind: SemanticChunkKind,
    text: String,
    section_path: Vec<String>,
}

#[derive(Debug, Clone)]
struct ChunkDraft {
    text: String,
    kind: SemanticChunkKind,
    section_path: Vec<String>,
    has_leading_overlap: bool,
    has_trailing_overlap: bool,
}

pub fn chunk_markdown_document(input: &str, config: &DocumentChunkConfig) -> Vec<DocumentChunk> {
    let max_chars = config.max_chars.max(1);
    let overlap_chars = config.overlap_chars.min(max_chars.saturating_sub(1));
    let blocks = parse_markdown_blocks(input);
    let mut drafts = Vec::new();
    let mut current: Option<ChunkDraft> = None;

    for block in blocks {
        if block.text.chars().count() > max_chars {
            flush_current(&mut current, &mut drafts);
            drafts.extend(split_oversized_block(&block, max_chars, overlap_chars));
            continue;
        }

        match current.take() {
            None => current = Some(ChunkDraft::from_block(block)),
            Some(mut draft) => {
                let same_section = draft.section_path == block.section_path;
                let combined_len = draft.text.chars().count() + 2 + block.text.chars().count();
                let keep_list_atomic =
                    block.kind == SemanticChunkKind::List || draft.kind == SemanticChunkKind::List;
                if same_section && combined_len <= max_chars && !keep_list_atomic {
                    draft.text.push_str("\n\n");
                    draft.text.push_str(&block.text);
                    if draft.kind != block.kind {
                        draft.kind = SemanticChunkKind::Mixed;
                    }
                    current = Some(draft);
                } else {
                    drafts.push(draft);
                    current = Some(ChunkDraft::from_block(block));
                }
            }
        }
    }

    flush_current(&mut current, &mut drafts);
    link_chunks(drafts)
}

fn parse_markdown_blocks(input: &str) -> Vec<MarkdownBlock> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = input.lines().collect();
    let mut section_path: Vec<String> = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            index += 1;
            continue;
        }

        if let Some((level, title)) = parse_heading(line) {
            section_path.truncate(level.saturating_sub(1));
            section_path.push(title.to_string());
            blocks.push(MarkdownBlock {
                kind: SemanticChunkKind::Heading,
                text: line.trim_end().to_string(),
                section_path: section_path.clone(),
            });
            index += 1;
            continue;
        }

        if is_fence_start(line) {
            let start = index;
            let fence = line.trim_start().chars().next().unwrap_or('`');
            index += 1;
            while index < lines.len() {
                let trimmed = lines[index].trim_start();
                index += 1;
                if trimmed.starts_with(&fence.to_string().repeat(3)) {
                    break;
                }
            }
            blocks.push(MarkdownBlock {
                kind: SemanticChunkKind::CodeFence,
                text: lines[start..index].join("\n").trim_end().to_string(),
                section_path: section_path.clone(),
            });
            continue;
        }

        if is_list_marker(line) {
            let start = index;
            index += 1;
            while index < lines.len() {
                let next = lines[index];
                if next.trim().is_empty() {
                    let following = next_nonblank_line(&lines, index + 1);
                    if following.is_some_and(is_list_marker) {
                        index += 1;
                        continue;
                    }
                    break;
                }
                if is_list_marker(next) || next.starts_with(' ') || next.starts_with('\t') {
                    index += 1;
                    continue;
                }
                break;
            }
            blocks.push(MarkdownBlock {
                kind: SemanticChunkKind::List,
                text: lines[start..index].join("\n").trim_end().to_string(),
                section_path: section_path.clone(),
            });
            continue;
        }

        let start = index;
        index += 1;
        while index < lines.len() {
            let next = lines[index];
            if next.trim().is_empty()
                || parse_heading(next).is_some()
                || is_fence_start(next)
                || is_list_marker(next)
            {
                break;
            }
            index += 1;
        }
        blocks.push(MarkdownBlock {
            kind: SemanticChunkKind::Paragraph,
            text: lines[start..index].join("\n").trim_end().to_string(),
            section_path: section_path.clone(),
        });
    }

    blocks
}

fn split_oversized_block(
    block: &MarkdownBlock,
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<ChunkDraft> {
    match block.kind {
        SemanticChunkKind::List => split_oversized_list(block, max_chars, overlap_chars),
        _ => split_text_with_overlap(block, max_chars, overlap_chars),
    }
}

fn split_oversized_list(
    block: &MarkdownBlock,
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<ChunkDraft> {
    let items = split_list_items(&block.text);
    if items.len() <= 1 {
        return split_text_with_overlap(block, max_chars, overlap_chars);
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut last_item = String::new();

    for item in items {
        let candidate_len = joined_len(&current, &item);
        if !current.is_empty() && candidate_len > max_chars {
            chunks.push(current);
            current = overlap_prefix(&last_item, overlap_chars);
        }

        if current.is_empty() {
            current = item.clone();
        } else {
            current.push('\n');
            current.push_str(&item);
        }
        last_item = item;
    }

    if !current.trim().is_empty() {
        chunks.push(current);
    }

    chunks
        .into_iter()
        .enumerate()
        .map(|(idx, text)| ChunkDraft {
            text,
            kind: SemanticChunkKind::List,
            section_path: block.section_path.clone(),
            has_leading_overlap: idx > 0,
            has_trailing_overlap: false,
        })
        .collect::<Vec<_>>()
        .mark_trailing_overlap()
}

fn split_text_with_overlap(
    block: &MarkdownBlock,
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<ChunkDraft> {
    let chars: Vec<char> = block.text.chars().collect();
    let mut chunks = Vec::new();
    let mut start = 0;

    while start < chars.len() {
        let end = chars.len().min(start + max_chars);
        let text = chars[start..end].iter().collect::<String>();
        chunks.push(ChunkDraft {
            text,
            kind: block.kind,
            section_path: block.section_path.clone(),
            has_leading_overlap: start > 0,
            has_trailing_overlap: end < chars.len(),
        });
        if end == chars.len() {
            break;
        }
        start = end.saturating_sub(overlap_chars);
        if start == end {
            start += 1;
        }
    }

    chunks
}

fn split_list_items(text: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = Vec::new();

    for line in text.lines() {
        if is_list_marker(line) && !current.is_empty() {
            items.push(current.join("\n"));
            current.clear();
        }
        current.push(line.to_string());
    }

    if !current.is_empty() {
        items.push(current.join("\n"));
    }

    items
}

fn parse_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let level = trimmed.chars().take_while(|ch| *ch == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.starts_with(' ') {
        return None;
    }
    let title = rest.trim();
    if title.is_empty() {
        return None;
    }
    Some((level, title))
}

fn is_fence_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

fn is_list_marker(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || ordered_list_marker(trimmed)
}

fn ordered_list_marker(trimmed: &str) -> bool {
    let Some((prefix, rest)) = trimmed.split_once(". ") else {
        return false;
    };
    !prefix.is_empty() && prefix.chars().all(|ch| ch.is_ascii_digit()) && !rest.is_empty()
}

fn next_nonblank_line<'a>(lines: &'a [&str], start: usize) -> Option<&'a str> {
    lines
        .iter()
        .skip(start)
        .copied()
        .find(|line| !line.trim().is_empty())
}

fn joined_len(left: &str, right: &str) -> usize {
    if left.is_empty() {
        right.chars().count()
    } else {
        left.chars().count() + 1 + right.chars().count()
    }
}

fn overlap_prefix(text: &str, overlap_chars: usize) -> String {
    if overlap_chars == 0 {
        String::new()
    } else {
        take_last_chars(text, overlap_chars)
    }
}

fn take_last_chars(text: &str, count: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let start = chars.len().saturating_sub(count);
    chars[start..].iter().collect()
}

trait MarkTrailingOverlap {
    fn mark_trailing_overlap(self) -> Self;
}

impl MarkTrailingOverlap for Vec<ChunkDraft> {
    fn mark_trailing_overlap(mut self) -> Self {
        let len = self.len();
        for (idx, chunk) in self.iter_mut().enumerate() {
            chunk.has_trailing_overlap = idx + 1 < len;
        }
        self
    }
}

impl ChunkDraft {
    fn from_block(block: MarkdownBlock) -> Self {
        Self {
            text: block.text,
            kind: block.kind,
            section_path: block.section_path,
            has_leading_overlap: false,
            has_trailing_overlap: false,
        }
    }
}

fn flush_current(current: &mut Option<ChunkDraft>, chunks: &mut Vec<ChunkDraft>) {
    if let Some(draft) = current.take() {
        chunks.push(draft);
    }
}

fn link_chunks(drafts: Vec<ChunkDraft>) -> Vec<DocumentChunk> {
    let len = drafts.len();
    drafts
        .into_iter()
        .enumerate()
        .map(|(ordinal, draft)| DocumentChunk {
            ordinal,
            bm25_text: draft.text.to_lowercase(),
            text: draft.text,
            semantic_kind: draft.kind,
            section_path: draft.section_path,
            prev_ordinal: ordinal.checked_sub(1),
            next_ordinal: (ordinal + 1 < len).then_some(ordinal + 1),
            has_leading_overlap: draft.has_leading_overlap,
            has_trailing_overlap: draft.has_trailing_overlap,
        })
        .collect()
}

/// One source turn used by semantic conversation chunking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub source_id: String,
    pub speaker: String,
    pub text: String,
    pub session_id: String,
    pub timestamp: Option<jiff::Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationChunkConfig {
    pub max_chars: usize,
    pub overlap_turns: usize,
    pub time_gap_seconds: i64,
    pub max_turns: usize,
}

impl Default for ConversationChunkConfig {
    fn default() -> Self {
        Self {
            max_chars: 1_800,
            overlap_turns: 1,
            time_gap_seconds: 30 * 60,
            max_turns: 24,
        }
    }
}

/// A semantic conversation chunk. `source_ids` are the original message IDs;
/// the chunk text may include a one-turn overlap for context, but every ID is
/// evidence for the text actually present in the chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationChunk {
    pub ordinal: usize,
    pub text: String,
    pub bm25_text: String,
    pub source_ids: Vec<String>,
    pub primary_source_id: String,
    pub start_time: Option<jiff::Timestamp>,
    pub end_time: Option<jiff::Timestamp>,
    pub prev_ordinal: Option<usize>,
    pub next_ordinal: Option<usize>,
}

/// Group ordered conversation turns into semantic chunks.
///
/// Boundaries are structural and temporal, not arbitrary token windows: a
/// chunk closes on the configured size/turn budget or a long silence. One
/// overlapping turn gives retrieval the surrounding context while retaining
/// every source ID for provenance.
#[cfg(test)]
pub(crate) fn chunk_conversation_turns(
    turns: &[ConversationTurn],
    config: &ConversationChunkConfig,
) -> Vec<ConversationChunk> {
    if turns.is_empty() {
        return Vec::new();
    }
    let mut ordered = turns.to_vec();
    ordered.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| natural_cmp(&left.source_id, &right.source_id))
    });

    let mut stream = TurnWindow::default();
    let mut chunks = Vec::new();
    for turn in ordered {
        if let Some(c) = stream.push(turn, config) {
            chunks.push(c);
        }
    }
    chunks.extend(stream.finish());
    chunks
}

/// Turns arrive in timestamp and natural source ID order. Only one active
/// chunk plus its overlap survives across calls.
#[derive(Default)]
pub(crate) struct TurnWindow {
    current: Vec<ConversationTurn>,
    chars: usize,
    carried: usize,
    ordinal: usize,
}
impl TurnWindow {
    pub(crate) fn push(
        &mut self,
        turn: ConversationTurn,
        config: &ConversationChunkConfig,
    ) -> Option<ConversationChunk> {
        let turn_chars = turn.text.chars().count();
        let gap = self
            .current
            .last()
            .zip(turn.timestamp)
            .and_then(|(prev, now)| prev.timestamp.map(|before| now.duration_since(before)))
            .is_some_and(|gap| gap.as_secs() > config.time_gap_seconds.max(1));
        let max = config.max_turns.max(1);
        let flush = gap
            || self.chars.saturating_add(turn_chars) > config.max_chars.max(200)
            || self.current.len() >= max;
        let out = if flush && !self.current.is_empty() {
            self.flush(config.overlap_turns.min(max - 1), true)
        } else {
            None
        };
        self.current.push(turn);
        self.chars = self.chars.saturating_add(turn_chars);
        out
    }
    pub(crate) fn finish(mut self) -> Option<ConversationChunk> {
        self.flush(0, false)
    }
    fn flush(&mut self, overlap: usize, more: bool) -> Option<ConversationChunk> {
        if self.current.len() <= self.carried {
            return None;
        }
        let chunk = conversation_chunk(&self.current, self.carried, self.ordinal, more);
        self.ordinal += 1;
        self.current
            .drain(..self.current.len().saturating_sub(overlap));
        self.carried = self.current.len();
        self.chars = self.current.iter().map(|t| t.text.chars().count()).sum();
        Some(chunk)
    }
}

/// Order source ids the way people number them: runs of digits compare as
/// numbers, so `s1:2` sorts before `s1:10`. Other runs compare as text.
pub(crate) fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let mut a = left.as_bytes();
    let mut b = right.as_bytes();
    while let (Some(&x), Some(&y)) = (a.first(), b.first()) {
        let ordering = if x.is_ascii_digit() && y.is_ascii_digit() {
            let a_len = a.iter().take_while(|c| c.is_ascii_digit()).count();
            let b_len = b.iter().take_while(|c| c.is_ascii_digit()).count();
            let (a_run, a_rest) = a.split_at(a_len);
            let (b_run, b_rest) = b.split_at(b_len);
            a = a_rest;
            b = b_rest;
            let a_digits = trim_leading_zeros(a_run);
            let b_digits = trim_leading_zeros(b_run);
            // Equal-length digit runs compare bytewise; no integer parse, so
            // an id of any length cannot overflow.
            a_digits
                .len()
                .cmp(&b_digits.len())
                .then_with(|| a_digits.cmp(b_digits))
                .then_with(|| a_run.len().cmp(&b_run.len()))
        } else {
            a = &a[1..];
            b = &b[1..];
            x.cmp(&y)
        };
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    a.len().cmp(&b.len())
}

fn trim_leading_zeros(digits: &[u8]) -> &[u8] {
    let zeros = digits.iter().take_while(|&&c| c == b'0').count();
    &digits[zeros.min(digits.len().saturating_sub(1))..]
}

/// Close `current` as one chunk. `carried` is how many of its leading turns
/// came from the previous chunk as overlap; the primary source is the first
/// turn after them, so it is always a turn this chunk introduces. Returns the
/// last `overlap` turns to carry into the next chunk.
fn conversation_chunk(
    current: &[ConversationTurn],
    carried: usize,
    ordinal: usize,
    more: bool,
) -> ConversationChunk {
    let text = current
        .iter()
        .map(|turn| format!("[{}] {}", turn.speaker, turn.text.trim()))
        .collect::<Vec<_>>()
        .join("\n");
    let primary_index = carried;
    ConversationChunk {
        ordinal,
        bm25_text: text.to_ascii_lowercase(),
        text,
        source_ids: current.iter().map(|turn| turn.source_id.clone()).collect(),
        primary_source_id: current[primary_index].source_id.clone(),
        start_time: current.first().and_then(|turn| turn.timestamp),
        end_time: current.last().and_then(|turn| turn.timestamp),
        prev_ordinal: ordinal.checked_sub(1),
        next_ordinal: more.then_some(ordinal + 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_list_together() {
        let chunks = chunk_markdown_document(
            "Intro text.\n\n- alpha\n- beta\n- gamma\n\nAfter.",
            &DocumentChunkConfig {
                max_chars: 120,
                overlap_chars: 10,
            },
        );

        let list_chunk = chunks
            .iter()
            .find(|chunk| chunk.text.contains("- alpha"))
            .expect("list chunk");
        assert_eq!(list_chunk.semantic_kind, SemanticChunkKind::List);
        assert!(list_chunk.text.contains("- beta"));
        assert!(list_chunk.text.contains("- gamma"));
    }

    #[test]
    fn links_prev_next_ordinals() {
        let chunks = chunk_markdown_document(
            "First paragraph is intentionally long enough.\n\nSecond paragraph also stands alone.\n\nThird paragraph.",
            &DocumentChunkConfig {
                max_chars: 44,
                overlap_chars: 8,
            },
        );

        assert!(chunks.len() >= 3);
        assert_eq!(chunks[0].prev_ordinal, None);
        assert_eq!(chunks[0].next_ordinal, Some(1));
        assert_eq!(chunks[1].prev_ordinal, Some(0));
        assert_eq!(chunks[1].next_ordinal, Some(2));
        assert_eq!(chunks.last().unwrap().next_ordinal, None);
    }

    #[test]
    fn splits_oversized_list_with_overlap() {
        let document =
            "- alpha alpha alpha\n- beta beta beta\n- gamma gamma gamma\n- delta delta delta";
        let chunks = chunk_markdown_document(
            document,
            &DocumentChunkConfig {
                max_chars: 42,
                overlap_chars: 18,
            },
        );

        assert!(chunks.len() > 1);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.semantic_kind == SemanticChunkKind::List)
        );
        assert!(chunks[0].has_trailing_overlap);
        assert!(chunks[1].has_leading_overlap);
        assert_eq!(chunks[0].next_ordinal, Some(1));
        assert_eq!(chunks[1].prev_ordinal, Some(0));
        assert!(chunks[1].text.contains("beta beta beta"));
    }

    #[test]
    fn conversation_chunks_keep_provenance_and_overlap() {
        let turns = vec![
            ConversationTurn {
                source_id: "s1:1".into(),
                speaker: "Adelaide".into(),
                text: "We adopted a dog named Biscuit.".into(),
                session_id: "session_1".into(),
                timestamp: "2023-05-08T13:56:00Z".parse().ok(),
            },
            ConversationTurn {
                source_id: "s1:2".into(),
                speaker: "Matilda".into(),
                text: "That is wonderful news!".into(),
                session_id: "session_1".into(),
                timestamp: "2023-05-08T13:57:00Z".parse().ok(),
            },
            ConversationTurn {
                source_id: "s1:3".into(),
                speaker: "Adelaide".into(),
                text: "Biscuit loves the park.".into(),
                session_id: "session_1".into(),
                timestamp: "2023-05-08T13:58:00Z".parse().ok(),
            },
        ];
        let chunks = chunk_conversation_turns(
            &turns,
            &ConversationChunkConfig {
                max_chars: 80,
                overlap_turns: 1,
                time_gap_seconds: 1800,
                max_turns: 2,
            },
        );
        assert!(chunks.len() >= 2);
        assert!(chunks[0].source_ids.contains(&"s1:1".to_string()));
        assert!(chunks[1].source_ids.contains(&"s1:2".to_string()));
        assert_eq!(chunks[0].next_ordinal, Some(1));
        assert_eq!(chunks[1].prev_ordinal, Some(0));
        assert!(chunks.iter().all(|chunk| !chunk.text.is_empty()));
    }

    fn turn_at(id: &str, text: &str, at: &str) -> ConversationTurn {
        ConversationTurn {
            source_id: id.into(),
            speaker: "Adelaide".into(),
            text: text.into(),
            session_id: "session_1".into(),
            timestamp: at.parse().ok(),
        }
    }

    /// Turns that share a timestamp (imported transcripts often date a whole session once)
    /// keep their dialogue order: s1:2 comes before s1:10, which a plain
    /// string comparison reverses.
    #[test]
    fn turns_with_one_timestamp_keep_their_numbered_order() {
        let turns: Vec<ConversationTurn> = (1..=12)
            .rev()
            .map(|i| turn_at(&format!("s1:{i}"), "short line", "2023-05-08T13:56:00Z"))
            .collect();
        let chunks = chunk_conversation_turns(
            &turns,
            &ConversationChunkConfig {
                max_turns: 24,
                overlap_turns: 0,
                ..ConversationChunkConfig::default()
            },
        );
        assert_eq!(chunks.len(), 1);
        let expected: Vec<String> = (1..=12).map(|i| format!("s1:{i}")).collect();
        assert_eq!(chunks[0].source_ids, expected);
    }

    /// Each chunk's primary source is a turn that is new in that chunk, never
    /// the overlap turn carried from the chunk before it, so no two chunks
    /// share one. A shared primary would make two chunks one row, and the later
    /// would overwrite the earlier.
    #[test]
    fn no_two_chunks_share_a_primary_source() {
        let long = "x".repeat(190);
        let turns = vec![
            turn_at("s1:1", &"a".repeat(50), "2023-05-08T13:56:00Z"),
            turn_at("s1:2", &"b".repeat(50), "2023-05-08T13:57:00Z"),
            turn_at("s1:3", &long, "2023-05-08T13:58:00Z"),
            turn_at("s1:4", &long, "2023-05-08T13:59:00Z"),
        ];
        let chunks = chunk_conversation_turns(
            &turns,
            &ConversationChunkConfig {
                max_chars: 200,
                overlap_turns: 1,
                time_gap_seconds: 1800,
                max_turns: 24,
            },
        );
        let primaries: Vec<&str> = chunks
            .iter()
            .map(|chunk| chunk.primary_source_id.as_str())
            .collect();
        let unique: std::collections::BTreeSet<&str> = primaries.iter().copied().collect();
        assert_eq!(unique.len(), primaries.len(), "{primaries:?}");
        for chunk in &chunks {
            assert!(chunk.source_ids.contains(&chunk.primary_source_id));
        }
        // The first chunk has no carried turn, so its primary is its first.
        assert_eq!(chunks[0].primary_source_id, "s1:1");
    }

    #[test]
    fn preserves_heading_section_path() {
        let chunks = chunk_markdown_document(
            "# Project\n\n## Design\n\nThe chunk belongs to the design section.",
            &DocumentChunkConfig {
                max_chars: 200,
                overlap_chars: 20,
            },
        );

        let chunk = chunks
            .iter()
            .find(|chunk| chunk.text.contains("design section"))
            .expect("section chunk");
        assert_eq!(chunk.section_path, vec!["Project", "Design"]);
    }
}
