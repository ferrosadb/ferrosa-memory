//! Module: validate versioned ontology content and shadow-evaluate proposed rules.
//! Correctness: Content is accepted only when paths, digests, metadata, and Datalog syntax are valid; shadow evaluation never mutates the input graph.
//! Last revised: 2026-09-11
//! Last changed: Added the first-run ontology package contract and proposal telemetry primitive.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::datalog::{self, Completeness};
use crate::types::FactSet;

/// Maximum size of one ontology resource loaded by the bounded local importer.
pub const MAX_RESOURCE_BYTES: u64 = 4 * 1024 * 1024;

/// Current manifest format understood by the memory importer.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Trust assigned to an ontology package by its issuer or local policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    Untrusted,
    Community,
    Verified,
    Local,
}

/// Kind of content carried by an ontology package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Vocabulary,
    PredicateCard,
    Rule,
    Help,
    Fixture,
}

/// Governed rule family used to decide whether an imported rule may be active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleProfile {
    Derivation,
    Authorization,
    Freshness,
    Setup,
}

/// Lifecycle of a rule in the content repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleLifecycle {
    Proposed,
    Approved,
    Active,
    Deprecated,
}

/// One manifest entry and its import-time governance metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OntologyResource {
    pub id: String,
    pub kind: ResourceKind,
    pub path: String,
    pub sha256: String,
    #[serde(default)]
    pub profile: Option<RuleProfile>,
    #[serde(default)]
    pub lifecycle: Option<RuleLifecycle>,
    #[serde(default)]
    pub permissioning: bool,
}

/// The signed/shareable metadata for one ontology content release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OntologyManifest {
    pub schema_version: u32,
    pub package_id: String,
    pub version: String,
    pub trust: TrustLevel,
    pub issuer: String,
    pub resources: Vec<OntologyResource>,
}

/// A resource after bounded reading and digest verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedResource {
    pub metadata: OntologyResource,
    pub content: String,
}

/// A validated package ready for graph ingestion or proposal indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedOntology {
    pub manifest: OntologyManifest,
    pub resources: Vec<ValidatedResource>,
}

/// Why an ontology package or rule was rejected.
#[derive(Debug, thiserror::Error)]
pub enum OntologyError {
    #[error("could not read ontology file {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("ontology manifest schema {found} is unsupported; expected {expected}")]
    UnsupportedSchema { found: u32, expected: u32 },
    #[error("ontology manifest field {field} must not be empty")]
    EmptyField { field: &'static str },
    #[error("ontology resource path is not safe: {0}")]
    UnsafePath(String),
    #[error("ontology resource {path} is {actual} bytes; limit is {limit}")]
    ResourceTooLarge {
        path: String,
        actual: u64,
        limit: u64,
    },
    #[error("ontology resource {path} is not a regular file")]
    NotAFile { path: String },
    #[error("ontology resource {path} has digest {actual}; manifest requires {expected}")]
    DigestMismatch {
        path: String,
        actual: String,
        expected: String,
    },
    #[error("resource {id} is missing a Datalog profile")]
    MissingRuleProfile { id: String },
    #[error("resource {id} is missing a Datalog lifecycle")]
    MissingRuleLifecycle { id: String },
    #[error("active permissioning rule {id} is not allowed in imported content")]
    ActivePermissioningRule { id: String },
    #[error("Datalog resource {id} is invalid: {source}")]
    InvalidDatalog {
        id: String,
        #[source]
        source: anyhow::Error,
    },
    #[error("ontology manifest is invalid: {source}")]
    InvalidManifest {
        #[source]
        source: serde_json::Error,
    },
}

/// Load and validate a manifest and all resources beneath `root`.
///
/// The importer checks file size before reading, rejects traversal paths, and
/// verifies every resource digest. It does not write graph facts or activate
/// rules; callers perform those governed operations separately.
pub fn validate_package(
    root: impl AsRef<Path>,
    manifest: OntologyManifest,
) -> Result<ValidatedOntology, OntologyError> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(OntologyError::UnsupportedSchema {
            found: manifest.schema_version,
            expected: MANIFEST_SCHEMA_VERSION,
        });
    }
    require_field("package_id", &manifest.package_id)?;
    require_field("version", &manifest.version)?;
    require_field("issuer", &manifest.issuer)?;

    let root = root.as_ref();
    let mut resources = Vec::with_capacity(manifest.resources.len());
    for metadata in &manifest.resources {
        require_field("resource.id", &metadata.id)?;
        require_field("resource.path", &metadata.path)?;
        require_digest(&metadata.sha256, &metadata.path)?;
        let path = safe_resource_path(root, &metadata.path)?;
        let content = read_bounded_utf8(&path, &metadata.path)?;

        if metadata.kind == ResourceKind::Rule {
            metadata
                .profile
                .ok_or_else(|| OntologyError::MissingRuleProfile {
                    id: metadata.id.clone(),
                })?;
            let lifecycle =
                metadata
                    .lifecycle
                    .ok_or_else(|| OntologyError::MissingRuleLifecycle {
                        id: metadata.id.clone(),
                    })?;
            if metadata.permissioning && lifecycle == RuleLifecycle::Active {
                return Err(OntologyError::ActivePermissioningRule {
                    id: metadata.id.clone(),
                });
            }
            datalog::parse_rules(&content).map_err(|source| OntologyError::InvalidDatalog {
                id: metadata.id.clone(),
                source,
            })?;
        }

        let actual = digest(&content);
        if actual != metadata.sha256 {
            return Err(OntologyError::DigestMismatch {
                path: metadata.path.clone(),
                actual,
                expected: metadata.sha256.clone(),
            });
        }
        resources.push(ValidatedResource {
            metadata: metadata.clone(),
            content,
        });
    }

    Ok(ValidatedOntology {
        manifest,
        resources,
    })
}

/// Read a JSON manifest from disk using the same bounded file policy.
pub fn load_manifest(path: impl AsRef<Path>) -> Result<OntologyManifest, OntologyError> {
    let path = path.as_ref();
    let content = read_bounded_utf8(path, &path.display().to_string())?;
    serde_json::from_str(&content).map_err(|source| OntologyError::InvalidManifest { source })
}

/// What a proposed rule would have done against an authorized snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowObservation {
    pub proposal_id: String,
    pub would_fire: bool,
    pub derived_fact_count: usize,
    pub complete: bool,
    pub proof_hash: String,
}

/// Evaluate a proposed rule without mutating `initial_facts`.
///
/// The proof hash is stable for the sorted derived-fact identities and can be
/// stored with a proposal observation. A truncated evaluation is never treated
/// as promotion evidence, even if it produced candidate facts.
pub fn shadow_evaluate(
    proposal_id: impl Into<String>,
    rule_text: &str,
    initial_facts: &FactSet,
    max_iterations: usize,
    max_facts: usize,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<ShadowObservation, anyhow::Error> {
    let rules = datalog::parse_rules(rule_text)?;
    // An unstratifiable proposal is an error, not a "complete" observation
    // that simply never fired (t_c16aac9a).
    let (_, derived, completeness) =
        datalog::evaluate_checked(&rules, initial_facts, max_iterations, max_facts, now)?;
    let mut evidence: Vec<String> = derived
        .iter()
        .map(|fact| {
            format!(
                "{}:{}:{}:{}",
                fact.rule_id, fact.src_id, fact.pred, fact.dst_id
            )
        })
        .collect();
    evidence.sort_unstable();
    let proof_hash = digest(&evidence.join("\n"));
    Ok(ShadowObservation {
        proposal_id: proposal_id.into(),
        would_fire: !derived.is_empty(),
        derived_fact_count: derived.len(),
        complete: completeness == Completeness::Settled,
        proof_hash,
    })
}

/// Approval kind used when promoting a shadowed rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotionApproval {
    ReadOnlyPolicy,
    ExplicitPermission,
}

/// Return whether a proposed rule may be elevated after shadow evaluation.
///
/// Permissioning rules require `ExplicitPermission`; the type makes it
/// impossible for a generic read-only review path to accidentally elevate an
/// access-granting rule.
pub fn can_promote_rule(
    resource: &OntologyResource,
    observation: &ShadowObservation,
    approval: PromotionApproval,
) -> bool {
    resource.kind == ResourceKind::Rule
        && resource.lifecycle == Some(RuleLifecycle::Proposed)
        && observation.complete
        && observation.would_fire
        && match (resource.permissioning, approval) {
            (true, PromotionApproval::ExplicitPermission) => true,
            (false, PromotionApproval::ReadOnlyPolicy | PromotionApproval::ExplicitPermission) => {
                true
            }
            (true, PromotionApproval::ReadOnlyPolicy) => false,
        }
}

fn require_field(field: &'static str, value: &str) -> Result<(), OntologyError> {
    if value.trim().is_empty() {
        Err(OntologyError::EmptyField { field })
    } else {
        Ok(())
    }
}

fn require_digest(value: &str, path: &str) -> Result<(), OntologyError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(OntologyError::DigestMismatch {
            path: path.to_owned(),
            actual: "invalid digest".to_owned(),
            expected: value.to_owned(),
        });
    }
    Ok(())
}

fn safe_resource_path(root: &Path, relative: &str) -> Result<PathBuf, OntologyError> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return Err(OntologyError::UnsafePath(relative.to_owned()));
    }
    let canonical_root = fs::canonicalize(root).map_err(|source| OntologyError::Io {
        path: root.display().to_string(),
        source,
    })?;
    let candidate = fs::canonicalize(root.join(path)).map_err(|source| OntologyError::Io {
        path: relative.to_owned(),
        source,
    })?;
    if !candidate.starts_with(&canonical_root) {
        return Err(OntologyError::UnsafePath(relative.to_owned()));
    }
    Ok(candidate)
}

fn read_bounded_utf8(path: &Path, display: &str) -> Result<String, OntologyError> {
    let metadata = fs::metadata(path).map_err(|source| OntologyError::Io {
        path: display.to_owned(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(OntologyError::NotAFile {
            path: display.to_owned(),
        });
    }
    if metadata.len() > MAX_RESOURCE_BYTES {
        return Err(OntologyError::ResourceTooLarge {
            path: display.to_owned(),
            actual: metadata.len(),
            limit: MAX_RESOURCE_BYTES,
        });
    }
    fs::read_to_string(path).map_err(|source| OntologyError::Io {
        path: display.to_owned(),
        source,
    })
}

fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Term;

    fn resource(permissioning: bool, lifecycle: RuleLifecycle) -> OntologyResource {
        OntologyResource {
            id: "setup.ready".to_owned(),
            kind: ResourceKind::Rule,
            path: "rules/setup/ready.dl".to_owned(),
            sha256: "0".repeat(64),
            profile: Some(if permissioning {
                RuleProfile::Authorization
            } else {
                RuleProfile::Setup
            }),
            lifecycle: Some(lifecycle),
            permissioning,
        }
    }

    #[test]
    fn shadow_evaluation_records_a_firing_without_mutating_facts() {
        let mut facts = FactSet::new();
        facts.insert("component", vec![Term::ConstStr("memory".to_owned())]);
        let before = facts.clone();
        let observation = shadow_evaluate(
            "setup.ready",
            r#"ready(X) :- component(X)."#,
            &facts,
            32,
            128,
            chrono::Utc::now(),
        )
        .unwrap();

        assert!(observation.would_fire);
        assert_eq!(observation.derived_fact_count, 1);
        assert!(observation.complete);
        assert_eq!(facts.facts, before.facts);
        assert_eq!(observation.proof_hash.len(), 64);
    }

    #[test]
    fn permissioning_rule_cannot_use_read_only_promotion() {
        let observation = ShadowObservation {
            proposal_id: "allow.read".to_owned(),
            would_fire: true,
            derived_fact_count: 1,
            complete: true,
            proof_hash: "a".repeat(64),
        };
        let permissioning = resource(true, RuleLifecycle::Proposed);
        assert!(!can_promote_rule(
            &permissioning,
            &observation,
            PromotionApproval::ReadOnlyPolicy
        ));
        assert!(can_promote_rule(
            &permissioning,
            &observation,
            PromotionApproval::ExplicitPermission
        ));
    }

    #[test]
    fn incomplete_shadow_observation_cannot_promote_setup_rule() {
        let observation = ShadowObservation {
            proposal_id: "setup.ready".to_owned(),
            would_fire: true,
            derived_fact_count: 1,
            complete: false,
            proof_hash: "b".repeat(64),
        };
        assert!(!can_promote_rule(
            &resource(false, RuleLifecycle::Proposed),
            &observation,
            PromotionApproval::ReadOnlyPolicy
        ));
    }

    #[test]
    fn package_validation_checks_digest_and_rule_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let rule = r#"ready(X) :- component(X)."#;
        let path = temp.path().join("ready.dl");
        std::fs::write(&path, rule).unwrap();
        let metadata = OntologyResource {
            id: "setup.ready".to_owned(),
            kind: ResourceKind::Rule,
            path: "ready.dl".to_owned(),
            sha256: digest(rule),
            profile: Some(RuleProfile::Setup),
            lifecycle: Some(RuleLifecycle::Active),
            permissioning: false,
        };
        let manifest = OntologyManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            package_id: "ferrosa.first-run".to_owned(),
            version: "0.1.0".to_owned(),
            trust: TrustLevel::Community,
            issuer: "test".to_owned(),
            resources: vec![metadata],
        };

        let package = validate_package(temp.path(), manifest).unwrap();
        assert_eq!(package.resources[0].content, rule);
    }

    #[test]
    fn package_validation_rejects_active_permissioning_rule() {
        let temp = tempfile::tempdir().unwrap();
        let rule = r#"allow(X) :- member(X)."#;
        std::fs::write(temp.path().join("allow.dl"), rule).unwrap();
        let manifest = OntologyManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            package_id: "test".to_owned(),
            version: "0.1.0".to_owned(),
            trust: TrustLevel::Community,
            issuer: "test".to_owned(),
            resources: vec![OntologyResource {
                id: "allow.member".to_owned(),
                kind: ResourceKind::Rule,
                path: "allow.dl".to_owned(),
                sha256: digest(rule),
                profile: Some(RuleProfile::Authorization),
                lifecycle: Some(RuleLifecycle::Active),
                permissioning: true,
            }],
        };

        assert!(matches!(
            validate_package(temp.path(), manifest),
            Err(OntologyError::ActivePermissioningRule { .. })
        ));
    }
}
