//! Calendar cues for source dialogue. Weekday alternatives stay distinct.
use jiff::{Span, civil::Date};
use std::sync::LazyLock;

static RELATIVE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?i)\b(?:yesterday|today|tomorrow|",
        r"(?:last|next) (?:week|month|year)|(?:last|next|on) (?:monday|tuesday|wednesday|thursday|friday|saturday|sunday)|",
        r"(?:a|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|[1-9][0-9]{0,2}) ",
        r"(?:days?|weeks?|months?|years?) ago)\b"
    )).expect("constant relative date regex")
});

// A following explicit calendar date outranks a relative weekday.
static DATE_SUFFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)^[,\s]*(?:\d|the\s+\d|(?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\s+\d)").unwrap()
});

static DURATION_QUALIFIER: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?i)(?:\d[.,/]|[-–]|\b(?:about|around|approximately|roughly|nearly|almost|over|than|or|to|",
        r"few|several|half|hundred|thousand|twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety))$"
    )).expect("constant duration qualifier regex")
});

pub(crate) fn expressions(text: &str) -> impl Iterator<Item = regex::Match<'_>> {
    RELATIVE.find_iter(text).filter(move |m| {
        let tail = text[m.end()..].trim_start();
        let phrase = m.as_str().to_ascii_lowercase();
        if phrase.contains(' ') && phrase.ends_with("day") && DATE_SUFFIX.is_match(tail) {
            return false;
        }
        if tail
            .split_whitespace()
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("of"))
        {
            return false;
        }
        // Do not turn the end of a range or an approximate duration into
        // a point observation (e.g. "2-3 days ago", "about a week ago").
        if !phrase.ends_with(" ago") {
            return true;
        }
        let before = text[..m.start()].trim_end();
        !DURATION_QUALIFIER
            .is_match(&before[before.floor_char_boundary(before.len().saturating_sub(40))..])
    })
}

fn elapsed(label: &str) -> Option<(i32, &str)> {
    let (raw, unit) = label.strip_suffix("_ago")?.split_once('_')?;
    let n = match raw {
        "a" => 1,
        _ => [
            "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
            "eleven", "twelve",
        ]
        .iter()
        .position(|&word| word == raw)
        .map(|i| i as i32 + 1)
        .or_else(|| raw.parse().ok())?,
    };
    if !(1..=999).contains(&n) || (n == 1) == unit.ends_with('s') {
        return None;
    }
    Some((n, unit.trim_end_matches('s')))
}

pub(crate) fn point(anchor: Date, label: &str) -> Option<Date> {
    let days = match label {
        "yesterday" => 1,
        "today" => 0,
        "tomorrow" => -1,
        _ => match elapsed(label)? {
            (n, "day") => n,
            (n, "week") => 7 * n,
            _ => return None,
        },
    };
    anchor.checked_add(Span::new().days(-days)).ok()
}

fn weekday_diff(anchor: Date, label: &str) -> Option<i8> {
    let (_, name) = label.split_once('_')?;
    let target = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ]
    .iter()
    .position(|&day| day == name)? as i8;
    Some(target - anchor.weekday().to_monday_zero_offset())
}

pub(crate) fn adjacent_weekdays(anchor: Date, label: &str) -> Option<(Date, Date)> {
    let diff = weekday_diff(anchor, label)?;
    let past = anchor
        .checked_add(Span::new().days(if diff < 0 { diff } else { diff - 7 }))
        .ok()?;
    let future = anchor
        .checked_add(Span::new().days(if diff > 0 { diff } else { diff + 7 }))
        .ok()?;
    Some((past, future))
}

fn weekday(anchor: Date, label: &str) -> Option<String> {
    let (which, _) = label.split_once('_')?;
    let diff = weekday_diff(anchor, label)?;
    if which == "on" {
        let (past, future) = adjacent_weekdays(anchor, label)?;
        let same = if diff == 0 {
            ", same day also possible"
        } else {
            ""
        };
        return Some(format!(
            "nearest past {past}, nearest future {future}{same}"
        ));
    }
    let (first, other) = weekday_readings(anchor, label)?;
    if first == other {
        return Some(first.to_string());
    }
    Some(format!(
        "ambiguous: nearest {first}, adjacent calendar week {other}"
    ))
}
pub(crate) fn weekday_readings(anchor: Date, label: &str) -> Option<(Date, Date)> {
    let (which, _) = label.split_once('_')?;
    let diff = weekday_diff(anchor, label)?;
    let dir = match which {
        "last" => -1,
        "next" => 1,
        _ => return None,
    };
    let calendar = diff + dir * 7;
    let nearest = if diff * dir > 0 { diff } else { calendar };
    let date = |n: i8| anchor.checked_add(Span::new().days(n)).ok();
    let first = date(nearest)?;
    Some((first, date(calendar)?))
}

fn describe(anchor: Date, label: &str) -> Option<String> {
    if let Some(date) = point(anchor, label) {
        return Some(date.to_string());
    }
    if let Some((n, unit)) = elapsed(label) {
        let span = match unit {
            "month" => Span::new().months(-n),
            "year" => Span::new().years(-n),
            _ => return None,
        };
        let date = anchor.checked_add(span).ok()?;
        return Some(format!("around {}-{:02}", date.year(), date.month()));
    }
    match label {
        "last_year" | "next_year" => Some(
            anchor
                .checked_add(Span::new().years(if label == "last_year" { -1 } else { 1 }))
                .ok()?
                .year()
                .to_string(),
        ),
        "last_week" | "next_week" | "last_month" | "next_month" => {
            let (first, n) = window(anchor, label)?;
            let last = first.checked_add(Span::new().days(n - 1)).ok()?;
            Some(format!("{first} through {last}"))
        }
        _ => weekday(anchor, label),
    }
}

pub(crate) fn window(anchor: Date, label: &str) -> Option<(Date, i8)> {
    match label {
        "last_week" | "next_week" => {
            let delta = if label == "last_week" { -7 } else { 7 };
            let offset = delta - anchor.weekday().to_monday_zero_offset();
            Some((anchor.checked_add(Span::new().days(offset)).ok()?, 7))
        }
        "last_month" | "next_month" => {
            let delta = if label == "last_month" { -1 } else { 1 };
            let first = anchor
                .first_of_month()
                .checked_add(Span::new().months(delta))
                .ok()?;
            Some((first, first.days_in_month()))
        }
        _ => Some((point(anchor, label)?, 1)),
    }
}

pub(crate) fn source_day(raw: &str) -> Option<Date> {
    if let Ok(day) = raw.parse::<Date>() {
        return Some(day);
    }
    if raw.parse::<jiff::Timestamp>().is_ok() {
        // The speaker's civil day can differ from the UTC storage bucket.
        return raw.get(..10)?.parse().ok();
    }
    Some(
        jiff::civil::DateTime::strptime("%I:%M %p on %d %B, %Y", raw)
            .ok()?
            .date(),
    )
}

/// Return bounded calendar guidance without rewriting or asserting the source.
/// The timestamp must belong to this utterance, not to ingestion or retrieval.
pub fn relative_date_hint(timestamp: &str, text: &str) -> Option<String> {
    let mut matches = expressions(text).peekable();
    matches.peek()?;
    let anchor = source_day(timestamp)?;
    let hints = matches
        .filter_map(|m| {
            let phrase = m.as_str();
            let label = phrase.to_ascii_lowercase().replace(' ', "_");
            let resolved = describe(anchor, &label)?;
            let prefix = text[..m.start()].rsplit(['.', '?', '!', ';', '\n']).next().unwrap_or_default();
            let planning = prefix.split(|c:char| !c.is_alphanumeric()).rev().filter(|w| !w.is_empty()).take(10)
                .any(|w| matches!(w.to_ascii_lowercase().as_str(), "plan"|"planned"|"planning"|"schedule"|"scheduled"|"booked"|"proposed"));
            if planning && (label.starts_with("next_") || label == "tomorrow") {
                Some(format!("statement {anchor}; proposed timing {phrase} → {resolved} (occurrence unconfirmed)"))
            } else {
                Some(format!("{phrase} → {resolved}"))
            }
        })
        .take(4)
        .collect::<Vec<_>>();
    (!hints.is_empty()).then(|| format!("Calendar at {anchor}: {}", hints.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_proposal_from_event_and_other_sentences() {
        let cue = relative_date_hint(
            "2024-12-09",
            "The ferry is booked for next month. I arrived yesterday.",
        )
        .unwrap();
        assert!(
            cue.contains("statement 2024-12-09")
                && cue.contains("2025-01-01")
                && cue.contains("occurrence unconfirmed")
        );
        assert!(cue.contains("yesterday → 2024-12-08"));
        assert!(
            !relative_date_hint("2024-12-09", "We planned it. Tomorrow is Monday.")
                .unwrap()
                .contains("proposed")
        );
    }
    #[test]
    fn offset_keeps_local_source_day_and_crosses_year() {
        let cue =
            relative_date_hint("2024-01-01T00:30:00+09:00", "Yesterday and two weeks ago").unwrap();
        assert!(
            cue.contains("2023-12-31") && cue.contains("2023-12-18"),
            "{cue}"
        );
    }
    #[test]
    fn durations_keep_their_granularity() {
        let cue = relative_date_hint("2024-02-29", "a year ago and two months ago").unwrap();
        assert!(cue.contains("around 2023-02") && !cue.contains("2023-02-"));
        assert!(cue.contains("around 2023-12"));
        let cue = relative_date_hint("2024-03-31", "last month").unwrap();
        assert!(cue.contains("2024-02-01 through 2024-02-29"));
    }
    #[test]
    fn weekday_readings_are_conditional() {
        let cue = relative_date_hint("9:10 pm on 9 February, 2023", "last Wednesday").unwrap();
        assert!(
            cue.contains("nearest 2023-02-08") && cue.contains("calendar week 2023-02-01"),
            "{cue}"
        );
        let cue = relative_date_hint("2024-01-01", "last Monday and next Monday").unwrap();
        assert!(
            !cue.contains("ambiguous") && cue.contains("2023-12-25") && cue.contains("2024-01-08")
        );
    }
    #[test]
    fn unreliable_anchors_and_partial_matches_are_ignored() {
        assert!(relative_date_hint("unknown", "yesterday").is_none());
        for phrase in [
            "last week of May",
            "about three days ago",
            "twenty one days ago",
            "half a day ago",
            "2-3 days ago",
            "1.5 weeks ago",
            "last weekend",
            "3 or 4 days ago",
            "last Monday of June",
        ] {
            assert!(
                relative_date_hint("2023-01-02", phrase).is_none(),
                "{phrase}"
            );
        }
    }

    #[test]
    fn unqualified_weekday_keeps_direction_open() {
        let cue = relative_date_hint("2023-03-13", "We met on Friday").unwrap();
        assert!(cue.contains("2023-03-10") && cue.contains("2023-03-17"));
        let cue = relative_date_hint("2023-03-13", "We meet on Monday").unwrap();
        assert!(cue.contains("same day"));
        assert!(relative_date_hint("2023-03-13", "on Friday, March 3").is_none());
    }
}
