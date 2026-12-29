//! The two GLiNER architectures behind one call.
use crate::extract::{Mention, Relation};
use crate::files::{Architecture, Export};
use crate::runtime;
use anyhow::Result;
use gliner2_rs::{InferenceParams, SpanConfig, SpanEngine};
use gliner25_rs::{BoundaryConfig, BoundaryEngine, BoundaryParams, Chunker};
use model_http::Failure;

/// Lowest score a span may have. Callers filter further by score.
const THRESHOLD: f32 = 0.3;

/// The group name both engines give to entity spans.
pub const ENTITIES: &str = "entities";

/// A loaded model.
pub enum Engine {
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
        Ok(match export.architecture() {
            Architecture::Boundary => {
                let config = BoundaryConfig::new(export.root())
                    .with_precision(gliner25_rs::Precision::Fp16)
                    .with_execution(gliner25_rs::ExecutionMode::Standard)
                    .with_intra_threads(threads)
                    .eager_heads();
                Self::Boundary(Box::new(BoundaryEngine::new(config)?))
            }
            Architecture::Span => {
                let config = SpanConfig::new(export.root())
                    .with_precision(gliner2_rs::Precision::Fp16)
                    .with_execution(gliner2_rs::ExecutionMode::Standard)
                    .with_intra_threads(threads);
                Self::Span(Box::new(SpanEngine::new(config)?))
            }
        })
    }

    /// Every span the model found for the labels and for each relation's roles.
    ///
    /// # Errors
    ///
    /// Inference failed.
    pub fn mentions(
        &mut self,
        text: &str,
        labels: &[String],
        relations: &[Relation],
    ) -> Result<Vec<Mention>, Failure> {
        match self {
            Self::Boundary(engine) => boundary(engine, text, labels, relations),
            Self::Span(engine) => span(engine, text, labels, relations),
        }
        .map_err(|error| failure(&error))
    }
}

/// Entities first, then the relations in request order. The prompt depends on
/// the order, and so do the scores.
fn boundary(
    engine: &mut BoundaryEngine,
    text: &str,
    labels: &[String],
    relations: &[Relation],
) -> Result<Vec<Mention>> {
    use gliner25_rs::SchemaTask;
    let entities = (!labels.is_empty()).then(|| SchemaTask::Entities(labels.to_vec()));
    let relations = relations
        .iter()
        .map(|r| SchemaTask::Relations(r.name.clone(), r.roles.clone()));
    let tasks: Vec<_> = entities.into_iter().chain(relations).collect();
    let params = BoundaryParams {
        threshold: THRESHOLD,
        ..Default::default()
    };
    let output = engine.extract_long_with(text, &tasks, &params, Chunker::default())?;
    let mentions = output.mentions.into_iter().map(|m| Mention {
        task: m.task,
        field: m.field,
        slot: 0,
        text: m.text,
        score: m.score,
        start: m.char_start,
        end: m.char_end,
    });
    Ok(mentions.collect())
}

fn span(
    engine: &mut SpanEngine,
    text: &str,
    labels: &[String],
    relations: &[Relation],
) -> Result<Vec<Mention>> {
    use gliner2_rs::SchemaTask;
    let entities = (!labels.is_empty()).then(|| SchemaTask::Entities(labels.to_vec()));
    let relations = relations
        .iter()
        .map(|r| SchemaTask::Relations(r.name.clone(), r.roles.clone()));
    let tasks: Vec<_> = entities.into_iter().chain(relations).collect();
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
