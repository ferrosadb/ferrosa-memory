//! The speaker priority is a ranking signal, never a candidate filter.
pub(super) fn mentioned(query: &str, speaker: &str) -> bool {
    let query = query.to_lowercase();
    let speaker = speaker.trim().to_lowercase();
    !speaker.is_empty()
        && query.match_indices(&speaker).any(|(i, _)| {
            let word = |ch: char| ch.is_alphanumeric() || ch == '_';
            !query[..i].ends_with(word) && !query[i + speaker.len()..].starts_with(word)
        })
}
pub(super) fn passage(speaker: &str, timestamp: Option<&str>, content: &str) -> String {
    match timestamp.filter(|t| !t.trim().is_empty()) {
        Some(time) => format!("{speaker} ({time}): {content}"),
        None => format!("{speaker}: {content}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn whole_names_and_multiple_speakers() {
        assert!(mentioned("What did JO and Lea Chen buy?", "Jo"));
        assert!(mentioned("What did JO and Lea Chen buy?", "Lea Chen"));
        assert!(!mentioned("What did Joelle buy?", "Jo"));
        assert!(!mentioned("What did Joelle buy?", ""));
    }
    #[test]
    fn exact_embedding_input() {
        assert_eq!(passage("Sam", Some("May 8"), "Hello"), "Sam (May 8): Hello");
        assert_eq!(passage("Sam", None, "Hello"), "Sam: Hello");
    }
}
