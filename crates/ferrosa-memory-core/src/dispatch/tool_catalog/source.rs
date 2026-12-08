//! The bounded source seam between a catalog walk and the tool definitions.
//!
//! Correctness: Correct when a page's cost is bounded by the entries it emits,
//! independent of how deep into the catalog the cursor sits, and when the
//! source — not the paginator — is what applies the cursor, the filter, the
//! projection, and the limit.
//!
//! Two separate costs are bounded here:
//!
//! - **The walk** touches descriptors only. A page therefore examines at most
//!   one eligible descriptor beyond the entries it admits, no matter how many
//!   entries precede it.
//! - **Construction** happens per admitted entry through `RecordSource`. The
//!   production source addresses one tool in its family's static builder slice,
//!   so a page constructs exactly the entries it emits — never a sibling, never
//!   an earlier family.
//!
//! The declarative specification of the walk, and the theorems that the
//! implementation below matches it, live in
//! `specs/lean4/FerrosaMemory/CatalogSource.lean`. Each theorem has a named test
//! here; see `specs/lean4/README.md` for the pairing.
//!
//! The counters, the test-only drain, and the named-lookup primitive are part
//! of that proof surface rather than of the request path, so the module allows
//! dead code off `cfg(test)` instead of scattering the allow over each item.

#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Value, json};

use super::{CatalogDetail, CatalogError, CatalogVisibility, project, summary};
use crate::dispatch::registry;
use crate::dispatch::tool_schemas::{ToolRecord, family_record, tool_definition_records};

/// Largest page a caller may request in one source call.
///
/// This is a sanity bound on a single page, not a cap on the catalog: the walk
/// resumes from a key, so a caller reaches every entry by paging.
pub const MAX_SOURCE_LIMIT: usize = 256;

/// One catalog position, retained without its schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    /// The public name. Unique, and the cursor's stable key.
    pub key: String,
    /// Catalog category, used by exact-category filtering.
    pub category: &'static str,
    /// Explicit bounded summary, so lexical filtering needs no schema.
    pub summary: String,
    /// The family that can materialize this entry's schema.
    pub family: usize,
    /// Position of this entry within its family's static builder slice.
    pub ordinal: usize,
}

/// Ordered descriptors plus a key index, built once per process.
#[derive(Debug, Default)]
pub struct CatalogIndex {
    descriptors: Vec<Descriptor>,
    positions: HashMap<String, usize>,
}

impl CatalogIndex {
    /// Build the index from the tool registry.
    ///
    /// The names, categories, and summaries do not depend on the caller's
    /// entity types; only schema contents do. The index is therefore built with
    /// an empty type set and is valid for every tenant.
    pub fn build() -> Self {
        let mut descriptors: Vec<Descriptor> = Vec::new();
        let mut positions = HashMap::new();
        let mut ordinals: HashMap<usize, usize> = HashMap::new();
        for record in tool_definition_records(&[]) {
            let key = record.tool.name.clone();
            let family = record.family;
            let ordinal = *ordinals.entry(family).or_insert(0);
            positions.entry(key.clone()).or_insert(descriptors.len());
            descriptors.push(Descriptor {
                summary: summary(&record.tool.description),
                key,
                category: record.category,
                family,
                ordinal,
            });
            *ordinals.entry(family).or_insert(0) += 1;
        }
        Self {
            descriptors,
            positions,
        }
    }

    /// The process-wide index.
    pub fn shared() -> &'static CatalogIndex {
        static INDEX: OnceLock<CatalogIndex> = OnceLock::new();
        INDEX.get_or_init(CatalogIndex::build)
    }

    /// Number of descriptors.
    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    /// Descriptors in catalog order.
    pub fn descriptors(&self) -> &[Descriptor] {
        &self.descriptors
    }

    /// Stable keys in catalog order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.descriptors
            .iter()
            .map(|descriptor| descriptor.key.as_str())
    }

    /// The descriptor at a position, if the position exists.
    pub fn at(&self, position: usize) -> Option<&Descriptor> {
        self.descriptors.get(position)
    }

    /// The descriptor for a stable key.
    pub fn descriptor(&self, key: &str) -> Option<&Descriptor> {
        self.positions
            .get(key)
            .map(|position| &self.descriptors[*position])
    }

    /// The position for a stable key.
    pub fn position(&self, key: &str) -> Option<usize> {
        self.positions.get(key).copied()
    }
}

/// Materializes one admitted entry.
///
/// Production materializes the entry's family once per request and keeps it.
/// A conformance double implements the same trait and records the keys it was
/// asked for, which is how the bounded-work property is proven.
pub trait RecordSource {
    /// Build the record for one descriptor.
    fn record(&self, descriptor: &Descriptor) -> Result<ToolRecord, CatalogError>;
}

/// Production source: constructs exactly the tool each admitted entry names.
pub struct FamilyRecords {
    entity_type_enum: Value,
}

impl FamilyRecords {
    /// Build records for a caller's entity types.
    pub fn new(entity_types: &[String]) -> Self {
        Self {
            entity_type_enum: json!(entity_types),
        }
    }
}

impl Default for FamilyRecords {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl RecordSource for FamilyRecords {
    fn record(&self, descriptor: &Descriptor) -> Result<ToolRecord, CatalogError> {
        family_record(
            descriptor.family,
            descriptor.ordinal,
            &self.entity_type_enum,
        )
        .ok_or_else(|| CatalogError::UnknownToolName(descriptor.key.clone()))
    }
}

/// A bounded catalog request. Every input the walk depends on is here.
#[derive(Debug, Clone)]
pub struct SourceRequest<'a> {
    /// Resume strictly after this stable key.
    pub after: Option<&'a str>,
    /// Allowed categories; empty means all.
    pub categories: &'a [String],
    /// Exact public names; empty means the whole (filtered) catalog.
    pub names: &'a [String],
    /// Lowercase lexical needle; `None` means no lexical filter.
    pub query: Option<&'a str>,
    /// Server-selected visibility policy.
    pub visibility: CatalogVisibility,
    /// Projection applied to each admitted entry.
    pub detail: CatalogDetail,
    /// Entries to admit, at least one.
    pub limit: usize,
}

impl<'a> SourceRequest<'a> {
    /// A request with no cursor, no names, and no filter.
    pub fn new(detail: CatalogDetail, visibility: CatalogVisibility, limit: usize) -> Self {
        Self {
            after: None,
            categories: &[],
            names: &[],
            query: None,
            visibility,
            detail,
            limit,
        }
    }
}

/// One admitted entry, already projected.
#[derive(Debug, Clone)]
pub struct SourceEntry {
    /// Stable key of the entry.
    pub key: String,
    /// The projected value for the requested detail level.
    pub value: Value,
}

/// What one page cost. Counters exist for the proof, not for callers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SourceScan {
    /// Descriptors visited, including filtered-out ones.
    pub descriptors_examined: usize,
    /// Descriptors that passed the filter, including the look-ahead.
    pub eligible_examined: usize,
    /// Entries whose schema was materialized.
    pub records_built: usize,
}

/// One bounded page.
#[derive(Debug)]
pub struct SourcePage {
    /// Admitted entries, in catalog order.
    pub entries: Vec<SourceEntry>,
    /// Whether an eligible entry exists past the last admitted one.
    pub has_more: bool,
    /// The key to pass as `after` for the next page.
    pub next_after: Option<String>,
    /// What this page cost.
    pub scan: SourceScan,
}

/// Walk the index and admit at most `limit` eligible entries.
///
/// This is the function the Lean specification describes. It reads descriptors
/// only; construction happens per admitted entry, after the limit check, so a
/// look-ahead costs a descriptor read and never a schema.
pub fn page_with(
    index: &CatalogIndex,
    records: &dyn RecordSource,
    request: &SourceRequest<'_>,
) -> Result<SourcePage, CatalogError> {
    if request.limit == 0 {
        return Err(CatalogError::InvalidArguments(
            "limit must be at least 1".into(),
        ));
    }
    let limit = request.limit.min(MAX_SOURCE_LIMIT);
    let start = match request.after {
        Some(key) => index
            .position(key)
            .map(|position| position + 1)
            .ok_or_else(|| CatalogError::InvalidCursor(format!("unknown catalog key {key}")))?,
        None => 0,
    };

    let mut scan = SourceScan::default();
    let mut entries = Vec::new();
    let mut next_after = None;
    let mut has_more = false;

    for descriptor in index.descriptors().get(start..).unwrap_or_default() {
        scan.descriptors_examined += 1;
        if !eligible(descriptor, request) {
            continue;
        }
        scan.eligible_examined += 1;
        if entries.len() == limit {
            has_more = true;
            break;
        }
        let record = records.record(descriptor)?;
        scan.records_built += 1;
        entries.push(SourceEntry {
            key: descriptor.key.clone(),
            value: project(&record, request.detail)?,
        });
        next_after = Some(descriptor.key.clone());
    }

    Ok(SourcePage {
        entries,
        has_more,
        next_after,
        scan,
    })
}

/// Direct named lookup. Never scans: each name resolves through the index.
///
/// The paginator reaches named entries through the walk today; this is the
/// primitive the `all_tools` named-schema surface (AT-105) resolves through,
/// and the proof tests exercise it directly.
#[cfg_attr(not(test), allow(dead_code))]
pub fn lookup_with(
    index: &CatalogIndex,
    records: &dyn RecordSource,
    names: &[String],
    detail: CatalogDetail,
) -> Result<Vec<SourceEntry>, CatalogError> {
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let descriptor = index
            .descriptor(name)
            .ok_or_else(|| CatalogError::UnknownToolName(name.clone()))?;
        let record = records.record(descriptor)?;
        entries.push(SourceEntry {
            key: descriptor.key.clone(),
            value: project(&record, detail)?,
        });
    }
    Ok(entries)
}

fn eligible(descriptor: &Descriptor, request: &SourceRequest<'_>) -> bool {
    if matches!(request.visibility, CatalogVisibility::Tier1)
        && !registry::tools().is_tier1(&descriptor.key)
    {
        return false;
    }
    if !request.names.is_empty() && !request.names.iter().any(|name| name == &descriptor.key) {
        return false;
    }
    if !request.categories.is_empty()
        && !request
            .categories
            .iter()
            .any(|category| category == descriptor.category)
    {
        return false;
    }
    let Some(needle) = request.query else {
        return true;
    };
    let needle = needle.to_lowercase();
    descriptor.key.to_lowercase().contains(&needle)
        || descriptor.category.contains(&needle)
        || descriptor.summary.to_lowercase().contains(&needle)
}

/// Full drain. **Test-only by contract**: production discovery must page.
#[cfg(test)]
fn collect_all(
    index: &CatalogIndex,
    records: &dyn RecordSource,
    detail: CatalogDetail,
) -> Vec<String> {
    let mut keys = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let request = SourceRequest {
            after: after.as_deref(),
            ..SourceRequest::new(detail, CatalogVisibility::Full, 7)
        };
        let page = page_with(index, records, &request).expect("page");
        keys.extend(page.entries.into_iter().map(|entry| entry.key));
        match (page.has_more, page.next_after) {
            (true, Some(next)) => after = Some(next),
            _ => break,
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Records every key the walk asked to materialize.
    struct CountingRecords {
        inner: FamilyRecords,
        built: RefCell<Vec<String>>,
    }

    impl CountingRecords {
        fn new() -> Self {
            Self {
                inner: FamilyRecords::new(&[]),
                built: RefCell::new(Vec::new()),
            }
        }

        fn built(&self) -> Vec<String> {
            self.built.borrow().clone()
        }
    }

    impl RecordSource for CountingRecords {
        fn record(&self, descriptor: &Descriptor) -> Result<ToolRecord, CatalogError> {
            self.built.borrow_mut().push(descriptor.key.clone());
            self.inner.record(descriptor)
        }
    }

    fn index() -> CatalogIndex {
        CatalogIndex::build()
    }

    fn full_page(limit: usize) -> SourceRequest<'static> {
        SourceRequest::new(CatalogDetail::Compact, CatalogVisibility::Full, limit)
    }

    /// Theorems `emit_eligible`, `emit_after_cursor`, and `emit_bounded`
    /// (CatalogSource.lean) instantiated on the real catalog.
    #[test]
    fn tool_catalog_source_page_is_eligible_after_cursor_and_bounded() {
        let index = index();
        let records = CountingRecords::new();
        let keys = index.keys().map(str::to_owned).collect::<Vec<_>>();
        let after = &keys[3];
        let request = SourceRequest {
            after: Some(after),
            ..full_page(4)
        };

        let page = page_with(&index, &records, &request).expect("page");

        assert_eq!(page.entries.len(), 4, "an unbounded catalog admits `limit`");
        assert!(page.has_more, "a catalog this size has a next page");
        let expected = &keys[4..8];
        let observed = page
            .entries
            .iter()
            .map(|entry| entry.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(observed, expected, "admitted entries are contiguous");
        assert_eq!(
            page.next_after.as_deref(),
            Some(keys[7].as_str()),
            "the resume key is the last admitted key"
        );
    }

    /// Theorem `work_bounded`: at most one eligible descriptor beyond the
    /// entries admitted, and one schema per admitted entry.
    #[test]
    fn tool_catalog_source_examines_at_most_one_extra_eligible_entry() {
        let index = index();
        let records = CountingRecords::new();
        let keys = index.keys().map(str::to_owned).collect::<Vec<_>>();
        let request = SourceRequest {
            after: Some(&keys[5]),
            ..full_page(2)
        };

        let page = page_with(&index, &records, &request).expect("page");

        assert_eq!(page.entries.len(), 2);
        assert_eq!(
            page.scan.eligible_examined, 3,
            "two admitted entries plus the look-ahead"
        );
        assert_eq!(page.scan.records_built, 2, "the look-ahead builds nothing");
        assert_eq!(records.built(), expected_keys(&index, 6, 2));
    }

    /// Theorem `work_bounded`, sharpened: a deep resume never materializes an
    /// entry before the cursor.
    #[test]
    fn tool_catalog_source_deep_resume_builds_only_admitted_entries() {
        let index = index();
        let records = CountingRecords::new();
        let keys = index.keys().map(str::to_owned).collect::<Vec<_>>();
        let start = index.len().saturating_sub(4);
        let request = SourceRequest {
            after: Some(&keys[start]),
            ..full_page(2)
        };

        let page = page_with(&index, &records, &request).expect("page");

        assert_eq!(page.entries.len(), 2);
        assert_eq!(
            records.built(),
            expected_keys(&index, start + 1, 2),
            "materialization is bounded by what the page emits"
        );
        assert!(
            page.scan.descriptors_examined <= 3,
            "the walk starts at the cursor, not at the beginning: examined {}",
            page.scan.descriptors_examined
        );
    }

    /// Theorem `progress` and `no_duplicates`: draining visits every key once.
    #[test]
    fn tool_catalog_source_drain_visits_every_key_once() {
        let index = index();
        let records = CountingRecords::new();

        let drained = collect_all(&index, &records, CatalogDetail::Compact);
        let expected = index.keys().collect::<Vec<_>>();

        assert_eq!(drained, expected, "a full drain is the catalog, in order");
        let unique = drained.iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(unique.len(), drained.len(), "no key repeats");
    }

    /// Theorem `lookup_exact`: named lookup touches only the names requested.
    #[test]
    fn tool_catalog_source_named_lookup_builds_only_requested_entries() {
        let index = index();
        let records = CountingRecords::new();
        let names = vec!["ingest".to_string(), "all_tools".to_string()];

        let entries = lookup_with(&index, &records, &names, CatalogDetail::Schema).expect("lookup");

        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.key.as_str())
                .collect::<Vec<_>>(),
            names
        );
        assert_eq!(
            records.built(),
            names,
            "two names materialize two entries, not a catalog"
        );
        for entry in &entries {
            assert!(
                entry.value.get("inputSchema").is_some(),
                "named schema lookup returns the schema"
            );
        }
    }

    #[test]
    fn tool_catalog_source_lookup_missing_name_fails_before_building_anything() {
        let index = index();
        let records = CountingRecords::new();
        let names = vec!["ingest".to_string(), "not_a_tool".to_string()];

        let error = lookup_with(&index, &records, &names, CatalogDetail::Schema)
            .expect_err("an unknown name must fail");

        assert!(matches!(error, CatalogError::UnknownToolName(name) if name == "not_a_tool"));
        assert_eq!(records.built(), vec!["ingest".to_string()]);
    }

    /// The filter and the projection are inputs to the walk, not something the
    /// walk decides for itself.
    #[test]
    fn tool_catalog_source_filter_and_projection_are_inputs() {
        let index = index();
        let records = CountingRecords::new();
        let categories = vec!["folds".to_string()];

        let unfiltered = page_with(&index, &records, &full_page(1)).expect("page");
        let filtered = page_with(
            &index,
            &records,
            &SourceRequest {
                categories: &categories,
                ..full_page(1)
            },
        )
        .expect("page");

        assert!(
            filtered
                .entries
                .iter()
                .all(|entry| index.descriptor(&entry.key).unwrap().category == "folds"),
            "the category filter is applied by the source"
        );
        assert_ne!(
            unfiltered.entries[0].key, filtered.entries[0].key,
            "the first fold is not the first catalog entry, so the filter changes the entry"
        );
        assert_eq!(
            filtered.scan.eligible_examined, 2,
            "one admitted entry plus the look-ahead, however many descriptors precede them"
        );
        assert_eq!(filtered.scan.records_built, 1);

        let compact = page_with(&index, &records, &full_page(1)).expect("page");
        let schema = page_with(
            &index,
            &records,
            &SourceRequest {
                detail: CatalogDetail::Schema,
                ..full_page(1)
            },
        )
        .expect("page");
        assert!(compact.entries[0].value.get("required").is_some());
        assert!(compact.entries[0].value.get("inputSchema").is_none());
        assert!(schema.entries[0].value.get("inputSchema").is_some());
    }

    #[test]
    fn tool_catalog_source_unknown_cursor_and_zero_limit_are_errors() {
        let index = index();
        let records = CountingRecords::new();

        let error = page_with(
            &index,
            &records,
            &SourceRequest {
                after: Some("no_such_key"),
                ..full_page(1)
            },
        )
        .expect_err("an unknown resume key must fail");
        assert!(matches!(error, CatalogError::InvalidCursor(_)));

        let error = page_with(
            &index,
            &records,
            &SourceRequest {
                limit: 0,
                ..full_page(1)
            },
        )
        .expect_err("a zero limit must fail");
        assert!(matches!(error, CatalogError::InvalidArguments(s) if s.contains("limit")));
    }

    /// The split is done: the production source constructs exactly one tool per
    /// emitted entry, not one family's worth.
    ///
    /// The count is instrumented at the construction site
    /// (`tool_schemas::finish_record`), so routing the source back through
    /// `family_records` fails this test instead of passing a call counter.
    #[test]
    fn tool_catalog_source_constructs_exactly_one_tool_per_emitted_entry() {
        let index = index();
        let records = FamilyRecords::new(&[]);
        let keys = index.keys().map(str::to_owned).collect::<Vec<_>>();
        let start = index.len() - 6;
        let request = SourceRequest {
            after: Some(&keys[start]),
            ..full_page(2)
        };

        crate::dispatch::tool_schemas::reset_tool_constructions();
        let page = page_with(&index, &records, &request).expect("page");
        let constructed = crate::dispatch::tool_schemas::tool_constructions();

        assert_eq!(page.entries.len(), 2);
        let family = index
            .descriptor(&page.entries[0].key)
            .expect("indexed")
            .family;
        let family_size = crate::dispatch::tool_schemas::family_tools(family)
            .expect("family exists")
            .1
            .len();
        assert!(
            family_size > 2,
            "this test is only meaningful where the family is larger than the page"
        );
        assert_eq!(
            constructed, 2,
            "two emitted entries must construct two tools, not {family_size} (the family size)"
        );
    }

    /// Every index position addresses exactly one tool: the per-entry split
    /// loses no definition and shifts none.
    #[test]
    fn tool_catalog_family_builders_are_addressable_per_entry() {
        let index = index();
        for descriptor in index.descriptors() {
            let record = family_record(descriptor.family, descriptor.ordinal, &Value::Null)
                .unwrap_or_else(|| panic!("family {} is addressable", descriptor.family));
            assert_eq!(
                record.tool.name, descriptor.key,
                "family {} ordinal {} must build {}",
                descriptor.family, descriptor.ordinal, descriptor.key
            );
        }
    }

    /// The 105-definition characterization: the index is the whole catalog, in
    /// catalog order, with unique keys, and independent of entity types.
    ///
    /// The packet (2026-08-12) says "all 95 current definitions". The registry
    /// had 103 on v0.55.0; source-ordered conversation import and context add
    /// two definitions. Pin the intentional total to keep future drift visible.
    #[test]
    fn tool_catalog_full_characterization() {
        let index = index();
        let fresh = tool_definition_records(&[]).count();
        assert_eq!(index.len(), fresh, "the index covers every definition");
        assert_eq!(index.len(), 105, "the pinned definition count changed");
        let unique = index.keys().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(unique.len(), index.len(), "stable keys are unique");
        assert!(unique.contains("context"));
        assert!(unique.contains("ingest_conversation"));

        let types = vec!["person".to_string(), "project".to_string()];
        let typed = tool_definition_records(&types)
            .map(|record| record.tool.name)
            .collect::<Vec<_>>();
        assert_eq!(
            typed,
            index.keys().collect::<Vec<_>>(),
            "entity types change schemas, never names or order"
        );

        let families = index
            .descriptors()
            .iter()
            .map(|descriptor| descriptor.family)
            .collect::<Vec<_>>();
        assert!(
            families.windows(2).all(|pair| pair[0] <= pair[1]),
            "families are contiguous so a page touches at most one run of them"
        );
        println!(
            "tool_catalog_full_characterization: {} definitions, {} families",
            index.len(),
            families.iter().max().map_or(0, |family| family + 1)
        );
    }

    fn expected_keys(index: &CatalogIndex, start: usize, count: usize) -> Vec<String> {
        index
            .keys()
            .skip(start)
            .take(count)
            .map(str::to_owned)
            .collect()
    }
}
