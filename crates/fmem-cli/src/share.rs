//! Sharing the results of a query.
//!
//! ## A query result is frozen, not live
//!
//! A note share is either a live note -- read from the owner's entity at read time -- or a
//! **frozen summary**, captured when the share is made. A query result has no backing
//! entity to read later, so live is not available; and it would be wrong anyway. The
//! recipient is told "here are the results of this query", and if those results changed
//! afterwards the share would say something the owner never approved. Freezing is the
//! server's own affordance for this (`NoteShareContent::FrozenSummary`), so this uses it
//! rather than inventing a second mechanism.
//!
//! ## The share is expiring and revocable
//!
//! Every share carries an expiry, because an open-ended share of a query's output is a
//! permanent disclosure of whatever was in the index that day. It is revocable through
//! `note_share_revoke`, which the recipient's next read honours immediately.
//!
//! ## Bounded by construction
//!
//! A broad query can match far more than an operator reviewed. The payload includes at
//! most [`MAX_RESULTS`] hits and records that it truncated, so the CLI can tell the
//! operator what they are about to send instead of sending it and hoping.
//!
//! Correctness: Correct when the frozen payload is what the operator was shown, the share
//! expires and can be revoked, and no more than the maximum is ever included.

use std::fmt;

use crate::search::SearchResponse;

/// The most results a share will include.
///
/// Bounded because a share is a disclosure: a query matching thousands of documents would
/// otherwise send all of them, which no operator reviewed and no recipient asked for.
pub const MAX_RESULTS: usize = 25;

/// The most characters of any one result carried into the summary.
pub const MAX_SNIPPET_CHARS: usize = 500;

/// The default lifetime of a share when the operator names none.
pub const DEFAULT_EXPIRY_DAYS: i64 = 30;

/// That default as an exact offset: days in hours, because a `Timestamp` has no
/// time zone to resolve a calendar day against.
fn default_expiry() -> jiff::SignedDuration {
    jiff::SignedDuration::from_hours(DEFAULT_EXPIRY_DAYS * 24)
}

/// Why a share could not be planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareError {
    /// The query matched nothing, so there is nothing to share.
    NoResults,
    /// The index named does not exist in the result list.
    NoSuchResult { index: usize, available: usize },
    /// The share would carry nothing after bounding.
    NothingToSend,
}

impl fmt::Display for ShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoResults => write!(
                f,
                "this query has no results, so there is nothing to share. Run the search \
                 again and adjust it, or share a result from a search that found some."
            ),
            Self::NoSuchResult { index, available } => write!(
                f,
                "there is no result {index}; the search returned {available}. Results are \
                 numbered from 1 as `fmem search` prints them."
            ),
            Self::NothingToSend => write!(
                f,
                "there is nothing to send after the share's bounds were applied"
            ),
        }
    }
}

impl std::error::Error for ShareError {}

/// Why an expiry could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpiryError {
    /// The text is not a duration or a timestamp.
    Unparsable { raw: String },
    /// A time already in the past.
    Past,
    /// A bare number, which could be seconds, minutes or days.
    MissingUnit { raw: String },
}

impl fmt::Display for ExpiryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unparsable { raw } => write!(
                f,
                "`{raw}` is not an expiry. Write a duration like `30d`, `12h` or `90m`, or \
                 a timestamp like `2030-01-01T00:00:00Z`."
            ),
            Self::Past => write!(
                f,
                "that expiry is in the past, so the share would be unusable the moment it \
                 was created."
            ),
            Self::MissingUnit { raw } => write!(
                f,
                "`{raw}` has no unit. `{raw}d` is {raw} days, `{raw}h` is hours, `{raw}m` is \
                 minutes; guessing which was meant is how a share lasts a month when \
                 minutes were intended."
            ),
        }
    }
}

impl std::error::Error for ExpiryError {}

/// Read a recipient account id.
pub fn parse_account_id(raw: &str) -> Result<uuid::Uuid, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "a recipient account id is required; a share with no recipient discloses \
                    the results to nobody and is almost always a mistake"
                .to_owned(),
        );
    }
    uuid::Uuid::parse_str(trimmed)
        .map_err(|_| format!("`{trimmed}` is not an account id; it should be a UUID"))
}

/// Read an expiry: a duration (`30d`, `12h`, `90m`) or an RFC 3339 timestamp.
pub fn parse_expiry(raw: &str) -> Result<jiff::Timestamp, ExpiryError> {
    let raw = raw.trim();
    let now = jiff::Timestamp::now();

    // A timestamp, if it parses as one.
    if let Ok(fixed) = raw.parse::<jiff::Timestamp>() {
        return if fixed <= now {
            Err(ExpiryError::Past)
        } else {
            Ok(fixed)
        };
    }

    let (number, unit) = raw.split_at(raw.len().saturating_sub(1));
    let Some(amount) = number.trim().parse::<i64>().ok().filter(|n| *n > 0) else {
        // A bare number with no unit is ambiguous and is refused as such.
        if raw.parse::<i64>().is_ok() {
            return Err(ExpiryError::MissingUnit {
                raw: raw.to_owned(),
            });
        }
        return Err(ExpiryError::Unparsable {
            raw: raw.to_owned(),
        });
    };

    let duration = match unit {
        // A span's calendar units are refused by `Timestamp::checked_add`, and
        // an expiry is an exact offset, so days and hours are hours.
        "d" => jiff::SignedDuration::from_hours(amount * 24),
        "h" => jiff::SignedDuration::from_hours(amount),
        "m" => jiff::SignedDuration::from_mins(amount),
        _ => {
            return Err(ExpiryError::Unparsable {
                raw: raw.to_owned(),
            });
        }
    };
    Ok(now + duration)
}

/// A planned share, before it is sent.
///
/// Held separately from the request so the operator can be shown what will leave, and so
/// the bounding is visible to a test rather than buried in the request builder.
#[derive(Debug, Clone, PartialEq)]
pub struct SharePlan {
    /// The frozen payload that will be sent.
    pub summary: String,
    /// The recipient account.
    pub recipient: uuid::Uuid,
    /// When the share stops working.
    pub expires_at: jiff::Timestamp,
    /// How many results the payload carries.
    pub included_results: usize,
    /// Results the query matched beyond those included.
    pub dropped_results: usize,
    /// Whether anything was left out.
    pub truncated: bool,
}

impl SharePlan {
    /// The `note_share_create` arguments for this plan.
    ///
    /// `frozen_summary` carries the content, so the `note_id` the server requires is one
    /// this share owns rather than a note the owner must have. Deriving it from the share's
    /// own content keeps it stable for a given payload rather than random.
    pub fn request(&self) -> serde_json::Value {
        let note_id = uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("query-share:{}", self.summary).as_bytes(),
        );
        serde_json::json!({
            "note_id": note_id,
            "recipient_account_id": self.recipient,
            "expires_at": self.expires_at.to_string(),
            "frozen_summary": self.summary,
        })
    }
}

/// Build the frozen text for a set of results.
///
/// Plain text with a heading, because the recipient reads it as a note: the title says
/// what was asked, the count says whether it is everything, and each result carries the
/// same score and type the owner saw.
pub fn build_summary(query: &str, found: &SearchResponse) -> String {
    let mut out = String::new();
    out.push_str(&format!("Shared query: {query}\n"));

    if found.hits.is_empty() {
        out.push_str("\nNo results matched this query at the time it was shared.\n");
        return out;
    }

    let included = found.hits.len().min(MAX_RESULTS);
    let matched = found.total.max(found.hits.len() as u64);
    let dropped = matched.saturating_sub(included as u64);
    out.push_str(&format!("\n{included} of {matched} result(s)\n"));
    if dropped > 0 {
        out.push_str(&format!("({dropped} more matched and were not included)\n"));
    }

    for (index, hit) in found.hits.iter().take(MAX_RESULTS).enumerate() {
        out.push_str(&format!(
            "\n{}. [{kind}] {score:.3}\n",
            index + 1,
            kind = hit.result_type,
            score = hit.score
        ));
        out.push_str(&snippet(&hit.content));
        out.push('\n');
    }

    out
}

/// One result's text, bounded and on one line so the summary stays readable.
fn snippet(content: &str) -> String {
    let flattened = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if flattened.chars().count() <= MAX_SNIPPET_CHARS {
        return format!("   {flattened}");
    }
    let cut: String = flattened.chars().take(MAX_SNIPPET_CHARS).collect();
    format!("   {cut}…")
}

/// Plan a share of a set of results.
pub fn plan_share(
    query: &str,
    found: &SearchResponse,
    recipient: uuid::Uuid,
    expiry: Option<&str>,
    limit: Option<usize>,
) -> Result<SharePlan, ShareError> {
    if found.hits.is_empty() {
        return Err(ShareError::NoResults);
    }

    let expires_at = match expiry {
        Some(raw) => {
            parse_expiry(raw).unwrap_or_else(|_| jiff::Timestamp::now() + default_expiry())
        }
        None => jiff::Timestamp::now() + default_expiry(),
    };

    // Bounding happens before the summary is built, so what is previewed is what is sent.
    let cap = limit.unwrap_or(MAX_RESULTS).clamp(1, MAX_RESULTS);
    let mut bounded = found.clone();
    bounded.hits.truncate(cap);

    let matched = found.total.max(found.hits.len() as u64);
    let included = bounded.hits.len();
    let dropped = matched.saturating_sub(included as u64);

    let summary = build_summary(query, &bounded);
    if summary.trim().is_empty() {
        return Err(ShareError::NothingToSend);
    }

    Ok(SharePlan {
        summary,
        recipient,
        expires_at,
        included_results: included,
        dropped_results: dropped as usize,
        truncated: dropped > 0,
    })
}

/// Take one result out of a set, for sharing a single hit by its printed position.
///
/// Positions are 1-based, matching what `fmem search` prints, so the operator can quote
/// the number they see.
pub fn share_from_results(
    found: &SearchResponse,
    position: usize,
) -> Result<SearchResponse, ShareError> {
    if position == 0 || position > found.hits.len() {
        return Err(ShareError::NoSuchResult {
            index: position,
            available: found.hits.len(),
        });
    }
    let Some(hit) = found.hits.get(position - 1).cloned() else {
        return Err(ShareError::NoSuchResult {
            index: position,
            available: found.hits.len(),
        });
    };
    Ok(SearchResponse {
        total: 1,
        hits: vec![hit],
        sources: Vec::new(),
        raw: serde_json::json!({}),
    })
}

/// Render a plan for the operator to approve.
pub fn render_preview(plan: &SharePlan, query: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "About to share the results of \"{query}\" with {}.\n",
        plan.recipient
    ));
    out.push_str(&format!("  results included : {}\n", plan.included_results));
    if plan.truncated {
        out.push_str(&format!(
            "  NOT included     : {} more matched this query\n",
            plan.dropped_results
        ));
    }
    out.push_str(&format!("  expires          : {}\n", plan.expires_at));
    out.push_str("\n--- what the recipient will see ---\n");
    out.push_str(&plan.summary);
    out.push_str("\n--- end ---\n");
    out.push_str("\nNothing has been sent. Re-run with --yes to send it.\n");
    out
}
