//! The two GLiNER architectures behind one call.
use crate::extract::{Mention, Range, Relation};
use crate::files::{Architecture, Export};
use crate::runtime;
use crate::windows::Reader;
use anyhow::Result;
use gliner2_rs::{InferenceParams, SpanConfig, SpanEngine};
use gliner25_rs::chunker::{merge, remap};
use gliner25_rs::{BoundaryConfig, BoundaryEngine, BoundaryParams, SchemaTask};
use model_http::Failure;

/// Lowest score a span may have. Callers filter further by score.
const THRESHOLD: f32 = 0.3;

/// The group name both engines give to entity spans.
pub const ENTITIES: &str = "entities";

/// What a model made of one text.
pub struct Found {
    pub mentions: Vec<Mention>,
    /// Stretches the model was not given.
    pub unread: Vec<Range>,
}

/// What finds the spans of a request.
pub trait Model: 'static {
    /// Every span found for the labels and for each relation's roles.
    ///
    /// # Errors
    ///
    /// The request is over a limit in tokens, or inference failed.
    fn mentions(
        &mut self,
        text: &str,
        labels: &[String],
        relations: &[Relation],
    ) -> Result<Found, Failure>;
}

/// A loaded GLiNER model.
pub struct Engine {
    network: Network,
    reader: Reader,
}

enum Network {
    Boundary(Box<BoundaryEngine>),
    Span(Box<SpanEngine>),
}

impl Engine {
    /// Load every part of the model, so a later request cannot find one
    /// missing. Verify the files first.
    ///
    /// # Errors
    ///
    /// ONNX Runtime refused a file, or inference would not run on the CPU.
    pub fn load(export: &Export, threads: usize) -> Result<Self> {
        runtime::check_device()?;
        let network = match export.architecture() {
            Architecture::Boundary => {
                let config = BoundaryConfig::new(export.root())
                    .with_precision(gliner25_rs::Precision::Fp16)
                    .with_execution(gliner25_rs::ExecutionMode::Standard)
                    .with_intra_threads(threads)
                    .eager_heads();
                Network::Boundary(Box::new(BoundaryEngine::new(config)?))
            }
            Architecture::Span => {
                let config = SpanConfig::new(export.root())
                    .with_precision(gliner2_rs::Precision::Fp16)
                    .with_execution(gliner2_rs::ExecutionMode::Standard)
                    .with_intra_threads(threads);
                Network::Span(Box::new(SpanEngine::new(config)?))
            }
        };
        let reader = Reader::open(export.root())?;
        Ok(Self { network, reader })
    }
}

impl Model for Engine {
    fn mentions(
        &mut self,
        text: &str,
        labels: &[String],
        relations: &[Relation],
    ) -> Result<Found, Failure> {
        // Entities first, then the relations in request order. The prompt
        // depends on the order, and so do the scores.
        let entities = (!labels.is_empty()).then(|| SchemaTask::Entities(labels.to_vec()));
        let relations = relations
            .iter()
            .map(|r| SchemaTask::Relations(r.name.clone(), r.roles.clone()));
        let tasks: Vec<_> = entities.into_iter().chain(relations).collect();
        match &mut self.network {
            Network::Boundary(engine) => boundary(engine, &self.reader, text, &tasks),
            Network::Span(engine) => {
                self.reader.check_whole(text, &tasks)?;
                let mentions = span(engine, text, tasks).map_err(|error| failure(&error))?;
                Ok(Found {
                    mentions,
                    unread: Vec::new(),
                })
            }
        }
    }
}

fn boundary(
    engine: &mut BoundaryEngine,
    reader: &Reader,
    text: &str,
    tasks: &[SchemaTask],
) -> Result<Found, Failure> {
    let params = BoundaryParams {
        threshold: THRESHOLD,
        ..Default::default()
    };
    let plan = reader.plan(text, tasks)?;
    let mut parts = Vec::with_capacity(plan.windows.len());
    for window in &plan.windows {
        let mut part = engine
            .extract_with(window.chunk.slice(&plan.text), tasks, &params)
            .map_err(|error| failure(&error))?;
        remap(&mut part, &window.chunk, &plan.text);
        parts.push(part);
    }
    plan.drop_cut_spans(&mut parts);
    let output = match parts.len() {
        1 => parts.remove(0),
        _ => merge(parts),
    };
    let mentions = output.mentions.into_iter().map(|m| {
        let (start, end) = (plan.original(m.char_start), plan.original(m.char_end));
        Mention {
            task: m.task,
            field: m.field,
            slot: 0,
            // Offsets that do not fit give no text, and `extract::sort` reports
            // that as an error.
            text: text.get(start..end).unwrap_or_default().to_owned(),
            score: m.score,
            start,
            end,
        }
    });
    Ok(Found {
        mentions: mentions.collect(),
        unread: plan.unread,
    })
}

fn span(engine: &mut SpanEngine, text: &str, tasks: Vec<SchemaTask>) -> Result<Vec<Mention>> {
    let tasks: Vec<_> = tasks.into_iter().map(span_task).collect();
    let params = InferenceParams {
        threshold: THRESHOLD,
        ..Default::default()
    };
    let output = engine.extract_with(text, &tasks, &params)?;
    let mentions = output.entities.into_iter().map(|e| Mention {
        task: e.task,
        field: e.label,
        slot: e.slot,
        text: e.text,
        score: e.score,
        start: e.char_start,
        end: e.char_end,
    });
    Ok(mentions.collect())
}

/// The two crates have the same type each.
fn span_task(task: SchemaTask) -> gliner2_rs::SchemaTask {
    use gliner2_rs::SchemaTask as Span;
    match task {
        SchemaTask::Entities(labels) => Span::Entities(labels),
        SchemaTask::Relations(name, roles) => Span::Relations(name, roles),
        SchemaTask::Classifications {
            task,
            labels,
            multi_label,
        } => Span::Classifications {
            task,
            labels,
            multi_label,
        },
    }
}

/// Both engines start a known error with a code. The rest of the message can
/// quote the text, so only the code decides what is logged.
fn failure(error: &anyhow::Error) -> Failure {
    let text = format!("{error:#}");
    let reason = if ["[E_GLI_001]", "[E_GLI_002]", "[E_GLI_003]"]
        .iter()
        .any(|code| text.starts_with(code))
    {
        "GLiNER ran out of memory"
    } else {
        "GLiNER inference failed"
    };
    Failure::model(reason, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_out_of_memory_is_told_apart() {
        let oom = gliner25_rs::GlinerError::OomDeviceStandard("9 bytes".into());
        let message = failure(&oom.into()).message().to_owned();
        assert!(message.starts_with("GLiNER ran out of memory"), "{message}");
        let other = failure(&anyhow::anyhow!("a tensor"));
        assert_eq!(other.message(), "GLiNER inference failed: a tensor");
        assert_eq!(other.status().as_u16(), 500);
    }
}
