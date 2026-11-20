//! The tag catalog: which tags exist, so a person can find one by its first
//! letters.
//!
//! `entity_by_tag` cannot answer that. It is keyed by search TERM (`SLSA/x.v2`
//! becomes `slsa`, `x`, `v2`), so it can say who carries a term but not what
//! tags there are. This table holds the tags themselves, keyed by a lowercased
//! copy so a prefix is a bounded, case-insensitive range read inside one
//! tenant's partition.
//!
//! It is a candidate index, not a count. A row is added when a tag is written
//! and never removed, so a tag whose last carrier is gone can still be listed;
//! the count for it comes from `entity_by_tag` and is then zero, and a
//! zero-count tag is not shown. Keeping a stored count would mean decrementing
//! and resetting counters, which drift, and the derived count is exact.

use crate::tag_access::validate_scope_tag;

/// The longest tag the catalog holds, in bytes. The same bound a scope applies,
/// so the catalog never offers a tag a request could not name.
pub const MAX_CATALOG_TAG_BYTES: usize = 128;

/// One row: the lowercased key it sorts by, and the tag as it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRow {
    pub key: String,
    pub tag: String,
}

/// The row for a tag, or None for one the catalog does not hold: empty, over
/// `MAX_CATALOG_TAG_BYTES`, or containing a character a scope refuses (a quote,
/// a backslash or a control character), because a suggestion nothing could use
/// is worse than none.
pub fn catalog_row(tag: &str) -> Option<CatalogRow> {
    if tag.is_empty() || tag.len() > MAX_CATALOG_TAG_BYTES || validate_scope_tag(tag).is_err() {
        return None;
    }
    Some(CatalogRow {
        key: tag.to_lowercase(),
        tag: tag.to_owned(),
    })
}

/// The `[lo, hi)` range of keys that start with `prefix`, case-insensitively.
/// `hi` is None for an empty prefix: everything from the start.
///
/// The upper bound is the prefix followed by the largest character. Text sorts
/// by its UTF-8 bytes, and no character sorts after `U+10FFFF`, so every key
/// that starts with the prefix falls below it.
pub fn prefix_bounds(prefix: &str) -> (String, Option<String>) {
    let lo = prefix.trim().to_lowercase();
    if lo.is_empty() {
        return (lo, None);
    }
    let hi = format!("{lo}{}", char::MAX);
    (lo, Some(hi))
}

pub fn insert_cql(keyspace: &str) -> String {
    format!("INSERT INTO {keyspace}.tag_catalog (tenant_id, tag_key, tag) VALUES (?, ?, ?)")
}

/// A prefix scan: `?` = tenant, then `lo`, then `hi`.
pub fn prefix_scan_cql(keyspace: &str, limit: usize) -> String {
    format!(
        "SELECT tag FROM {keyspace}.tag_catalog \
         WHERE tenant_id = ? AND tag_key >= ? AND tag_key < ? LIMIT {limit}"
    )
}

/// An unbounded-prefix scan: `?` = tenant, then `lo`.
pub fn all_scan_cql(keyspace: &str, limit: usize) -> String {
    format!(
        "SELECT tag FROM {keyspace}.tag_catalog \
         WHERE tenant_id = ? AND tag_key >= ? LIMIT {limit}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_keeps_the_tag_as_written_and_sorts_by_its_lowercase() {
        let row = catalog_row("Finance/Q3").unwrap();
        assert_eq!(row.tag, "Finance/Q3");
        assert_eq!(row.key, "finance/q3");
    }

    #[test]
    fn the_key_lowercases_beyond_ascii() {
        assert_eq!(catalog_row("Café").unwrap().key, "café");
        assert_eq!(catalog_row("ÉCOLE").unwrap().key, "école");
    }

    #[test]
    fn a_tag_a_scope_would_refuse_is_not_held() {
        for bad in ["", "a\"b", "a\\b", "a\nb", "a\u{0}b", "a\tb"] {
            assert_eq!(catalog_row(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_tag_over_the_byte_bound_is_not_held_and_one_at_it_is() {
        assert!(catalog_row(&"a".repeat(MAX_CATALOG_TAG_BYTES)).is_some());
        assert_eq!(catalog_row(&"a".repeat(MAX_CATALOG_TAG_BYTES + 1)), None);
        // Bytes, not characters: 65 two-byte characters is 130 bytes.
        assert_eq!(catalog_row(&"é".repeat(65)), None);
    }

    #[test]
    fn ordinary_punctuation_and_spaces_are_fine() {
        for ok in [
            "a.b",
            "a/b",
            "a b",
            "a'b",
            "#tag",
            "100%",
            "team:ops",
            "日本語",
        ] {
            assert!(catalog_row(ok).is_some(), "{ok:?}");
        }
    }

    #[test]
    fn a_prefix_is_a_half_open_range_on_the_lowercased_key() {
        let (lo, hi) = prefix_bounds("Fin");
        assert_eq!(lo, "fin");
        let hi = hi.expect("a non-empty prefix has an upper bound");
        for inside in ["fin", "fina", "finance", "fin/x", "finzzzz"] {
            assert!(lo.as_str() <= inside && inside < hi.as_str(), "{inside}");
        }
        for outside in ["fi", "fio", "fim", "g", "ein", ""] {
            assert!(
                !(lo.as_str() <= outside && outside < hi.as_str()),
                "{outside}"
            );
        }
    }

    #[test]
    fn an_empty_prefix_has_no_upper_bound() {
        assert_eq!(prefix_bounds(""), (String::new(), None));
        assert_eq!(prefix_bounds("   "), (String::new(), None));
    }

    #[test]
    fn a_prefix_is_trimmed() {
        assert_eq!(prefix_bounds("  Fin ").0, "fin");
    }

    #[test]
    fn the_insert_names_the_table_and_takes_three_values() {
        let cql = insert_cql("agent_memory");
        assert!(cql.contains("agent_memory.tag_catalog"), "{cql}");
        assert_eq!(cql.matches('?').count(), 3, "{cql}");
        for column in ["tenant_id", "tag_key", "tag"] {
            assert!(cql.contains(column), "{cql}");
        }
    }

    #[test]
    fn the_scans_are_bounded_and_one_partition_wide() {
        let bounded = prefix_scan_cql("agent_memory", 41);
        assert!(bounded.contains("tenant_id = ?"), "{bounded}");
        assert!(
            bounded.contains("tag_key >= ?") && bounded.contains("tag_key < ?"),
            "{bounded}"
        );
        assert!(bounded.ends_with("LIMIT 41"), "{bounded}");
        assert_eq!(bounded.matches('?').count(), 3);
        let all = all_scan_cql("agent_memory", 41);
        assert!(
            all.contains("tenant_id = ?") && all.contains("tag_key >= ?"),
            "{all}"
        );
        assert!(!all.contains("tag_key < ?"), "{all}");
        assert!(all.ends_with("LIMIT 41"), "{all}");
        assert_eq!(all.matches('?').count(), 2);
    }

    #[test]
    fn a_held_tag_is_always_one_a_scope_accepts() {
        for tag in ["finance", "Q3-review", "a b", "日本語"] {
            let row = catalog_row(tag).unwrap();
            assert!(validate_scope_tag(&row.tag).is_ok());
        }
    }

    // ---- the SQL these helpers write is the SQL the migration creates -----------

    const DDL: &str = include_str!("../../../ddl/068_tag_catalog.cql");
    const ROLES: &str = include_str!("../../../ddl/100_roles.cql");

    #[test]
    fn the_migration_creates_the_table_the_helpers_write_to() {
        assert!(DDL.contains("agent_memory.tag_catalog"), "{DDL}");
        for column in ["tenant_id uuid", "tag_key   text", "tag       text"] {
            assert!(DDL.contains(column), "missing `{column}` in the DDL");
        }
        // One partition per tenant, sorted by the lowercased key: what makes a
        // prefix a bounded range read, and what the scans rely on.
        assert!(
            DDL.contains("PRIMARY KEY (tenant_id, tag_key, tag)"),
            "{DDL}"
        );
    }

    #[test]
    fn every_column_a_helper_names_is_in_the_migration() {
        let cql = format!(
            "{} {} {}",
            insert_cql("agent_memory"),
            prefix_scan_cql("agent_memory", 1),
            all_scan_cql("agent_memory", 1)
        );
        for column in ["tenant_id", "tag_key", "tag"] {
            assert!(cql.contains(column) && DDL.contains(column), "{column}");
        }
    }

    #[test]
    fn the_application_role_may_write_the_catalog() {
        assert!(
            ROLES.contains("GRANT MODIFY ON agent_memory.tag_catalog"),
            "ferrosa_user writes catalog rows from the entity write path"
        );
    }

    #[test]
    fn the_migration_is_registered_after_the_projections_it_extends() {
        let versions: Vec<u32> = crate::migration::MIGRATIONS
            .iter()
            .map(|m| m.version)
            .collect();
        assert!(
            versions.windows(2).all(|w| w[0] < w[1]),
            "versions must ascend: {versions:?}"
        );
        let catalog = crate::migration::MIGRATIONS
            .iter()
            .find(|m| m.ddl.contains("tag_catalog"))
            .expect("the tag catalog migration is registered");
        let projections = crate::migration::MIGRATIONS
            .iter()
            .find(|m| m.ddl.contains("entity_by_tag"))
            .expect("the tag projections migration is registered");
        assert!(catalog.version > projections.version);
    }
}
