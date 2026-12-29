//! What each Dream and query stage asks the extraction server for.
use super::*;
use crate::models::{ExtractorClient, ModelError, RelationSchema};
use anyhow::{Context, Result};

/// Entity labels of a question.
const QUESTION: &[&str] = &[
    "person",
    "organization",
    "location",
    "date",
    "activity",
    "topic",
    "relationship",
];
/// Entity labels of a source passage.
const EVIDENCE: &[&str] = &[
    "person",
    "organization",
    "location",
    "object",
    "topic",
    "activity",
    "event",
    "date",
    "relationship",
];

/// Named things in a question, by label.
pub(super) async fn spans(query: &str) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let reply = request(query, QUESTION, &[]).await?;
    parse(query, &reply)
}

/// Entities and one `head`/`tail` pair per predicate of a source passage.
pub(in crate::ontology_reasoning) async fn evidence(
    text: &str,
    predicates: &[String],
) -> Result<Value, ModelError> {
    let relations: Vec<_> = predicates
        .iter()
        .map(|name| RelationSchema {
            name: name.clone(),
            roles: vec!["head".into(), "tail".into()],
        })
        .collect();
    request(text, EVIDENCE, &relations).await
}

/// The relation that takes any verb, and its roles.
pub(in crate::ontology_reasoning) const ACTION: &str = "action";
pub(in crate::ontology_reasoning) const ACTION_ROLES: [&str; 3] = [
    "who performed the action",
    "action verb",
    "object affected by the action",
];

/// Who did what to whom in a source passage.
pub(in crate::ontology_reasoning) async fn roles(text: &str) -> Result<Value, ModelError> {
    let action = RelationSchema {
        name: ACTION.into(),
        roles: ACTION_ROLES.map(String::from).into(),
    };
    request(text, &[], &[action]).await
}

/// Longest text of one request. A longer text is read in parts.
const TEXT_BYTES: usize = 8 << 10;
/// A server that refuses this little text will not take a smaller part.
const SMALLEST: usize = 512;
/// Most relations of one request.
const RELATIONS: usize = 64;
/// HTTP status of a request that is over a server's limits.
const TOO_LARGE: u16 = 413;

/// Ask for `labels` and `relations` in `text`. The offsets of the spans are
/// those of `text`, also when the server saw it in parts.
async fn request(
    text: &str,
    labels: &[&str],
    relations: &[RelationSchema],
) -> Result<Value, ModelError> {
    let models = crate::models::current();
    let client = models.extractor()?;
    let mut spans = Vec::new();
    let mut slots = 0;
    let mut limit = TEXT_BYTES;
    // Entities are asked for once, with the first group of relations.
    let mut asked = labels;
    let mut groups = relations.chunks(RELATIONS);
    let mut group = groups.next().unwrap_or_default();
    loop {
        let mut start = 0;
        while start < text.len() {
            let part = first_part(&text[start..], limit);
            match ask(client, part, asked, group).await {
                Ok(reply) => {
                    slots = append(&mut spans, reply, start, slots);
                    start += part.len();
                }
                Err(ModelError::Status { status, .. })
                    if status == TOO_LARGE && part.len() > SMALLEST =>
                {
                    limit = (part.len() / 2).max(SMALLEST);
                    tracing::debug!(limit, "extraction server refused a text as too large");
                }
                Err(ModelError::Status { status, .. }) if status == TOO_LARGE => {
                    let reason = format!(
                        "the server refuses {} bytes of text with {} labels and {} relations \
                         as too large",
                        part.len(),
                        asked.len(),
                        group.len()
                    );
                    return Err(ModelError::Request {
                        role: "extractor",
                        reason,
                    });
                }
                Err(error) => return Err(error),
            }
        }
        asked = &[];
        let Some(next) = groups.next() else { break };
        group = next;
    }
    Ok(serde_json::json!({ "spans": spans }))
}

async fn ask(
    client: &ExtractorClient,
    text: &str,
    labels: &[&str],
    relations: &[RelationSchema],
) -> Result<Vec<Value>, ModelError> {
    let key = client.request(text, labels, relations).to_string();
    crate::dream_pipeline::memo::infer(
        "extractor",
        key.as_bytes(),
        client.extract(text, labels, relations),
    )
    .await
}

/// The start of `text` that fits in `limit` bytes. It ends after a sentence,
/// or between words when half of the limit holds no whole sentence.
fn first_part(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let head = &text[..text.floor_char_boundary(limit)];
    let after = |found: Option<(usize, &str)>| found.map(|(i, s)| i + s.len());
    let sentence = after(
        head.rmatch_indices(char::is_whitespace)
            .find(|(i, s)| *s == "\n" || head[..*i].ends_with(['.', '!', '?'])),
    )
    .filter(|end| *end > limit / 2);
    let end = sentence
        .or_else(|| after(head.rmatch_indices(char::is_whitespace).next()))
        .unwrap_or(head.len());
    &head[..end]
}

/// Move the spans of a part that starts at `offset` into the whole text, and
/// number its relations from `slots` on. Slots of different parts would
/// otherwise join into one relation. Returns the next free slot.
fn append(spans: &mut Vec<Value>, part: Vec<Value>, offset: usize, slots: u64) -> u64 {
    let mut next = slots;
    for mut span in part {
        for i in [5, 6] {
            if let Some(at) = span[i].as_u64() {
                span[i] = (at + offset as u64).into();
            }
        }
        if span[0] != "entities"
            && let Some(slot) = span[1].as_u64()
        {
            span[1] = slot.saturating_add(slots).into();
            next = next.max(slot.saturating_add(slots).saturating_add(1));
        }
        spans.push(span);
    }
    next
}

fn parse(query: &str, v: &Value) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut out = BTreeMap::<String, BTreeSet<String>>::new();
    for a in v["spans"].as_array().context("missing spans")? {
        if let (Some(kind), Some(text), Some(score)) = (a[2].as_str(), a[3].as_str(), a[4].as_f64())
            && (0.4..=1.).contains(&score)
            && !text.is_empty()
            && query.contains(text)
            && QUESTION.contains(&kind)
        {
            out.entry(kind.into()).or_default().insert(norm(text));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Answer, EndpointConfig, Models, ModelsConfig, Stub, scoped};
    use serde_json::json;
    use std::sync::Arc;

    fn models(url: &str) -> Arc<Models> {
        let extractor = EndpointConfig {
            base_url: url.into(),
            model: "m".into(),
            ..Default::default()
        };
        let config = ModelsConfig {
            extractor,
            ..Default::default()
        };
        Arc::new(Models::from_config(&config).unwrap())
    }

    #[tokio::test]
    async fn question_spans_are_grouped_and_low_scores_dropped() {
        let stub = Stub::json(json!({"entities":[
            {"label":"person","text":"Lee","score":0.9,"start":4,"end":7},
            {"label":"topic","text":"garden","score":0.2,"start":11,"end":17}]}))
        .await;
        let found = scoped(models(&stub.url), spans("Did Lee's garden grow?"))
            .await
            .unwrap_err();
        assert!(found.to_string().contains("byte offsets"), "{found}");
        let found = scoped(models(&stub.url), spans("Did Lee or garden?"))
            .await
            .unwrap();
        assert_eq!(found["person"], BTreeSet::from(["lee".to_owned()]));
        assert!(!found.contains_key("topic"));
    }

    #[tokio::test]
    async fn stages_ask_for_their_own_labels_and_slots() {
        let stub = Stub::json(json!({"entities":[],"relations":[]})).await;
        scoped(models(&stub.url), async {
            evidence("Lee owns it", &["owns".into()]).await.unwrap();
            roles("Lee owns it").await.unwrap();
        })
        .await;
        let seen = stub.seen();
        assert_eq!(seen[0].body["labels"].as_array().unwrap().len(), 9);
        assert_eq!(
            seen[0].body["relations"][0]["roles"],
            json!(["head", "tail"])
        );
        assert_eq!(seen[1].body["labels"], json!([]));
        assert_eq!(seen[1].body["relations"][0]["name"], "action");
    }

    /// Finds each "Lee owns <word>" in the text it is sent, and takes at most
    /// `limit` bytes.
    async fn owners(limit: usize) -> Stub {
        Stub::start(move |request| {
            let text = request.body["text"].as_str().unwrap();
            if text.len() > limit {
                return Answer::Raw(413, String::new());
            }
            let filler = |slot: usize, role: &str, word: &str, start: usize| {
                json!({"name":"owns","slot":slot,"role":role,"text":word,"score":0.9,
                    "start":start,"end":start + word.len()})
            };
            let found = text.match_indices("Lee owns ").enumerate();
            let relations: Vec<_> = found
                .flat_map(|(slot, (at, lead))| {
                    let thing = at + lead.len();
                    let word = text[thing..].split('.').next().unwrap();
                    [
                        filler(slot, "head", "Lee", at),
                        filler(slot, "tail", word, thing),
                    ]
                })
                .collect();
            let people = text.match_indices("Lee").map(|(at, word)| {
                json!({"label":"person","text":word,"score":0.9,"start":at,"end":at + 3})
            });
            Answer::Json(json!({"entities":people.collect::<Vec<_>>(),"relations":relations}))
        })
        .await
    }

    /// The things Lee owns, checked against their places in `text`.
    fn owned(text: &str, reply: &Value) -> Vec<String> {
        let mut slots = BTreeMap::<u64, Vec<String>>::new();
        for span in reply["spans"].as_array().unwrap() {
            let at = |i: usize| usize::try_from(span[i].as_u64().unwrap()).unwrap();
            assert_eq!(text.get(at(5)..at(6)), span[3].as_str());
            if span[0] == "owns" {
                let words = slots.entry(span[1].as_u64().unwrap()).or_default();
                words.push(span[3].as_str().unwrap().into());
            }
        }
        let pairs = slots.into_values().map(|words| {
            assert_eq!((words.len(), words[0].as_str()), (2, "Lee"), "{words:?}");
            words[1].clone()
        });
        pairs.collect()
    }

    #[tokio::test]
    async fn a_long_text_is_read_in_parts_and_keeps_its_offsets_and_relations() {
        // "é" is two bytes, so that no part may end inside of it.
        let things: Vec<_> = (0..1200).map(|i| format!("café {i}")).collect();
        let text: String = things.iter().map(|t| format!("Lee owns {t}. ")).collect();
        assert!(text.len() > 2 * TEXT_BYTES);
        for limit in [usize::MAX, 3000] {
            let stub = owners(limit).await;
            let reply = scoped(models(&stub.url), evidence(&text, &["owns".into()]))
                .await
                .unwrap();
            assert_eq!(owned(&text, &reply), things, "{limit}");
            let sent = stub.seen();
            assert!(sent.iter().all(|request| {
                let part = request.body["text"].as_str().unwrap();
                part.len() <= TEXT_BYTES && part.starts_with("Lee owns ")
            }));
        }
    }

    #[test]
    fn a_text_without_spaces_is_still_split() {
        let text = "é".repeat(TEXT_BYTES);
        assert_eq!(first_part(&text, 1001).len(), 1000);
        assert_eq!(first_part("One two. Three", 12), "One two. ");
        assert_eq!(first_part("A. two three four", 12), "A. two ");
    }

    #[tokio::test]
    async fn a_server_that_takes_no_part_is_an_error_and_not_an_empty_reply() {
        let stub = owners(0).await;
        let text = "Lee owns a bike. ".repeat(200);
        let error = scoped(models(&stub.url), evidence(&text, &["owns".into()]))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("too large"), "{message}");
        assert!(!message.contains("bike"), "{message}");
        assert!(
            stub.seen().len() < 10,
            "the text is halved a few times only"
        );
    }

    #[tokio::test]
    async fn many_relations_are_asked_for_in_groups() {
        let stub = Stub::json(json!({"entities":[],"relations":[]})).await;
        let names: Vec<_> = (0..RELATIONS + 1).map(|i| format!("r{i}")).collect();
        scoped(models(&stub.url), evidence("Lee owns it", &names))
            .await
            .unwrap();
        let seen = stub.seen();
        let sizes: Vec<_> = seen
            .iter()
            .map(|r| {
                let count = |key: &str| r.body[key].as_array().unwrap().len();
                (count("labels"), count("relations"))
            })
            .collect();
        assert_eq!(sizes, [(EVIDENCE.len(), RELATIONS), (0, 1)]);
    }

    #[tokio::test]
    async fn no_server_is_an_error_that_names_the_setting() {
        let error = roles("Lee owns it").await.unwrap_err();
        assert!(error.to_string().contains("[models.extractor]"), "{error}");
    }
}
