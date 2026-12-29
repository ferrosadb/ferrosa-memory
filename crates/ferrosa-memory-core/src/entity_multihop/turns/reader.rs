//! What the reader sees of each selected turn: its date, speaker and words,
//! plus the labelled annotations `[search] turn_features` asks for.
use super::*;

pub(crate) fn calendar_hint(hint: Option<&str>) -> Option<String> {
    let raw = hint?;
    let fields = serde_json::from_str::<Value>(raw).ok();
    let cue = fields
        .as_ref()
        .and_then(|v| v["calendar"].as_str())
        .unwrap_or(raw);
    (cue.starts_with("Reported ") || cue.starts_with("Calendar at ")).then(|| cue.to_owned())
}

// Preserve the original caption and distinguish generated observations from
// speaker text. Long index passages stay outside the reader context.
fn append_image_details(line: &mut String, details: &Value) {
    let mut started = false;
    for key in ["scene", "objects", "actions", "text"] {
        let Some(value) = details[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !started {
            line.push_str(" [Generated image details (unverified)");
            started = true;
        }
        line.push_str("; ");
        line.push_str(key);
        line.push_str(": ");
        for ch in value.chars().take(320) {
            line.push(match ch {
                '[' => '(',
                ']' => ')',
                c if c.is_whitespace() || c.is_control() => ' ',
                c => c,
            });
        }
    }
    if started {
        line.push(']');
    }
}

fn line(hit: &SearchResult, guide: &evidence::Guide<'_>) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(&hit.content).ok()?;
    let id = v["id"].as_str()?.to_owned();
    let text = v["content"].as_str()?;
    let stamp = v["timestamp"].as_str().unwrap_or_default();
    let mut line = format!(
        "{}{}: {text}",
        v["timestamp"]
            .as_str()
            .map(|d| format!("[{d}] "))
            .unwrap_or_default(),
        v["speaker"].as_str()?,
    );
    if guide.images.contains(&hit.id)
        && let Some(label) = v["blip_caption"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        line.push_str(&format!(" [Automatic image caption: {label}]"));
        append_image_details(&mut line, &v["image_details"]);
    }
    let cue = calendar_hint(hit.hint.as_deref());
    let plan = guide
        .plans
        .contains(&hit.id)
        .then(|| evidence::scheduled(stamp, text))
        .flatten();
    // The plan already states the date the turn's own words resolve to.
    let repeated =
        plan.is_some() && cue == crate::temporal::relative::relative_date_hint(stamp, text);
    if let Some(cue) = cue.filter(|_| !repeated) {
        line.push_str(&format!(" [Derived calendar evidence: {cue}]"));
    }
    if let Some(plan) = plan {
        line.push_str(&plan);
    }
    Some((id, line))
}

/// Give every hit the line a reader should be shown for it.
pub(super) fn assemble(query: &str, snapshot: &Snapshot, hits: &mut [SearchResult]) {
    let guide = evidence::Guide::new(query, snapshot, hits);
    if !(guide.visual || guide.scheduled || guide.aggregate || windows::enabled()) {
        return;
    }
    let lines = hits.iter().map(|hit| line(hit, &guide));
    let Some(mut lines) = lines.collect::<Option<Vec<_>>>() else {
        return;
    };
    if guide.aggregate {
        evidence::group(snapshot, query, hits, &mut lines);
    }
    for (hit, (_, line)) in hits.iter_mut().zip(lines) {
        let mut fields = json!({ "reader_line": line });
        if let Some(cue) = hit.hint.take() {
            fields["calendar"] = json!(cue);
        }
        hit.hint = Some(fields.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hit(details: Value) -> SearchResult {
        entry_to_result(&EntityEntry {
            entity_id: Uuid::from_u128(1),
            context_snippet: json!({"id":"m:1","content":"Photo","speaker":"A","session_id":"s","timestamp":"May","blip_caption":"a cat","image_details":details}).to_string(),
            ..Default::default()
        })
    }
    #[test]
    fn details_follow_the_original_caption_only_for_selected_images() {
        let shown = hit(
            json!({"objects":"blue collar", "scene":"window", "text":"tag]\n[B", "actions":null, "extra":"skip"}),
        );
        let mut guide = evidence::Guide::default();
        assert_eq!(line(&shown, &guide).unwrap().1, "[May] A: Photo");
        guide.images.insert(shown.id);
        assert_eq!(
            line(&shown, &guide).unwrap().1,
            "[May] A: Photo [Automatic image caption: a cat] [Generated image details (unverified); scene: window; objects: blue collar; text: tag) (B]"
        );
        let bare = hit(json!({"text":"  ", "objects":42}));
        assert_eq!(
            line(&bare, &guide).unwrap().1,
            "[May] A: Photo [Automatic image caption: a cat]"
        );
    }
    #[test]
    fn a_calendar_cue_is_labelled() {
        let mut dated = hit(Value::Null);
        dated.hint = Some("Calendar at X".into());
        assert_eq!(
            line(&dated, &evidence::Guide::default()).unwrap().1,
            "[May] A: Photo [Derived calendar evidence: Calendar at X]"
        );
    }
}
