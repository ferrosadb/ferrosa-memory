//! Skills as named knowledge records.
//!
//! A skill is an entity of type `skill` in the tenant-global session. Its slug
//! is `entity_name`, its body is `context_snippet`, its one-line summary is
//! `description` and its display title is `properties.title`.
//!
//! The phone's Overview editor used to ask for `skills/assemblyscript/SKILL.md`,
//! a file path, and nothing on this side answered it. Lookup here is by exact
//! slug: never a substring, never a path.

use crate::storage::Storage;
use crate::types::{EntityEntry, EntityScope, MemoryState, TenantContext};

pub const SKILL_TYPE: &str = "skill";
pub const MIN_BODY_CHARS: usize = 256;
pub const MAX_BODY_CHARS: usize = 2_048;
/// How many slugs an "unknown skill" error names.
pub const MAX_KNOWN_LISTED: usize = 50;

/// The slug the Overview editor asks for.
pub const OVERVIEW_ASSEMBLYSCRIPT: &str = "overview-assemblyscript";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRecord {
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillLookup {
    Found(SkillRecord),
    /// `asked` is what the caller sent, `known` the slugs that exist.
    Unknown {
        asked: String,
        known: Vec<String>,
    },
}

/// A skill this server carries from the start.
#[derive(Debug, Clone, Copy)]
pub struct SeedSkill {
    pub slug: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    pub body: &'static str,
    pub tags: &'static [&'static str],
}

/// The two names callers used before skills had slugs. Only these: an alias
/// table that grows is substring matching again.
const LEGACY_ALIASES: &[(&str, &str)] = &[
    ("skills/assemblyscript/skill.md", OVERVIEW_ASSEMBLYSCRIPT),
    ("overview/dashboard.ts", OVERVIEW_ASSEMBLYSCRIPT),
];

pub fn normalize(name: &str) -> String {
    let key = name.trim().to_lowercase();
    LEGACY_ALIASES
        .iter()
        .find(|(legacy, _)| *legacy == key)
        .map_or(key, |(_, slug)| (*slug).to_owned())
}

/// Clamp to `MIN_BODY_CHARS..=MAX_BODY_CHARS` and cut on characters, so a
/// multi-byte character is never split.
pub fn bounded(body: &str, max_chars: usize) -> String {
    let limit = max_chars.clamp(MIN_BODY_CHARS, MAX_BODY_CHARS);
    body.chars().take(limit).collect()
}

fn record(entry: &EntityEntry) -> SkillRecord {
    SkillRecord {
        slug: entry.entity_name.clone(),
        title: entry
            .properties
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&entry.entity_name)
            .to_owned(),
        summary: entry.description.clone().unwrap_or_default(),
        body: entry.context_snippet.clone(),
    }
}

/// Find a skill by exact slug in the tenant-global session.
///
/// A retracted skill is not served, and a miss is never an empty success: it
/// names the skills that exist so the caller can recover.
pub async fn lookup<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    name: &str,
) -> anyhow::Result<SkillLookup> {
    let session = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
    let slug = normalize(name);
    if let Some(entry) = storage
        .entity_find_by_exact_name(ctx, session, &slug, SKILL_TYPE)
        .await?
        && entry.state.is_retrievable()
    {
        return Ok(SkillLookup::Found(record(&entry)));
    }
    let mut known: Vec<String> = storage
        .entity_list_session(ctx, session)
        .await?
        .into_iter()
        .filter(|e| e.entity_type == SKILL_TYPE && e.state.is_retrievable())
        .map(|e| e.entity_name)
        .collect();
    known.sort();
    known.dedup();
    known.truncate(MAX_KNOWN_LISTED);
    Ok(SkillLookup::Unknown {
        asked: name.to_owned(),
        known,
    })
}

/// Add the skills this server carries that it does not have yet. Returns how
/// many were added. A skill that exists in any state is left alone, so a person's
/// edit, or a deliberate retraction, is never undone by a restart.
pub async fn seed<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    skills: &[SeedSkill],
) -> anyhow::Result<usize> {
    let session = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
    let mut added = 0;
    for skill in skills {
        if storage
            .entity_find_by_exact_name(ctx, session, skill.slug, SKILL_TYPE)
            .await?
            .is_some()
        {
            continue;
        }
        let entry = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: uuid::Uuid::new_v4(),
            session_id: session,
            entity_name: skill.slug.to_owned(),
            entity_type: SKILL_TYPE.to_owned(),
            source_fold_id: None,
            context_snippet: skill.body.to_owned(),
            entity_embedding: None,
            confidence: 1.0,
            state: MemoryState::default(),
            created_at: jiff::Timestamp::now(),
            description: Some(skill.summary.to_owned()),
            description_embedding: None,
            tags: skill.tags.iter().map(|t| (*t).to_owned()).collect(),
            properties: serde_json::json!({ "title": skill.title }),
            content_hash: None,
            updated_at: None,
            scope: EntityScope::Global,
            ingested_by_session: None,
        };
        storage.entity_put(ctx, &entry).await?;
        added += 1;
    }
    Ok(added)
}

/// Skills every server starts with. The phone carries an offline copy of the
/// same record (`SkillCatalogue` in ferrosa-mobile); a change to the contract
/// must be made in both.
pub const BUNDLED: &[SeedSkill] = &[SeedSkill {
    slug: OVERVIEW_ASSEMBLYSCRIPT,
    title: "Overview layout in AssemblyScript",
    summary: "How to edit the declarative Overview render function: allowed blocks and actions.",
    body: "The Overview is a declarative AssemblyScript render function. It returns a version-one \
ControlCenterDocument JSON value. Allowed blocks are status, attention, sessions, activity, \
quickActions. Allowed actions are blueprints, approvals, sessions, memory, runtimes, work. \
Include at least one block. Use each block and quick-action value at most once, with no \
more than six quick actions. Edit overview/dashboard.ts's render() document and return the \
complete source.",
    tags: &["skill", "ferrosa-ui", "control-center", "assemblyscript"],
}];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::tenant_global_session_uuid;
    use crate::storage::mock::MockStorage;
    use uuid::Uuid;

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        }
    }

    async fn put(
        storage: &MockStorage,
        ctx: &TenantContext,
        session: Uuid,
        name: &str,
        entity_type: &str,
        body: &str,
        state: MemoryState,
    ) {
        let entry = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            session_id: session,
            entity_name: name.into(),
            entity_type: entity_type.into(),
            source_fold_id: None,
            context_snippet: body.into(),
            entity_embedding: None,
            confidence: 1.0,
            state,
            created_at: jiff::Timestamp::now(),
            description: Some(format!("summary of {name}")),
            description_embedding: None,
            tags: vec!["skill".into()],
            properties: serde_json::json!({ "title": format!("Title of {name}") }),
            content_hash: None,
            updated_at: None,
            scope: EntityScope::Global,
            ingested_by_session: None,
        };
        storage.entity_put(ctx, &entry).await.unwrap();
    }

    fn global(ctx: &TenantContext) -> Uuid {
        tenant_global_session_uuid(ctx.tenant_id)
    }

    #[tokio::test]
    async fn a_skill_is_found_by_its_exact_slug() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        put(
            &storage,
            &ctx,
            global(&ctx),
            "overview-assemblyscript",
            "skill",
            "the body",
            MemoryState::Active,
        )
        .await;
        let found = lookup(&storage, &ctx, "overview-assemblyscript")
            .await
            .unwrap();
        assert_eq!(
            found,
            SkillLookup::Found(SkillRecord {
                slug: "overview-assemblyscript".into(),
                title: "Title of overview-assemblyscript".into(),
                summary: "summary of overview-assemblyscript".into(),
                body: "the body".into(),
            })
        );
    }

    #[tokio::test]
    async fn lookup_is_exact_and_never_a_substring() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        put(
            &storage,
            &ctx,
            global(&ctx),
            "overview-assemblyscript",
            "skill",
            "b",
            MemoryState::Active,
        )
        .await;
        for near in [
            "overview",
            "assemblyscript",
            "overview-assemblyscript-secrets",
            "dashboard",
        ] {
            assert!(
                matches!(
                    lookup(&storage, &ctx, near).await.unwrap(),
                    SkillLookup::Unknown { .. }
                ),
                "{near} must not match"
            );
        }
    }

    #[tokio::test]
    async fn case_and_the_two_legacy_paths_resolve() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        put(
            &storage,
            &ctx,
            global(&ctx),
            OVERVIEW_ASSEMBLYSCRIPT,
            "skill",
            "b",
            MemoryState::Active,
        )
        .await;
        for name in [
            "Overview-AssemblyScript",
            "  overview-assemblyscript ",
            "skills/assemblyscript/SKILL.md",
            "overview/dashboard.ts",
        ] {
            assert!(
                matches!(
                    lookup(&storage, &ctx, name).await.unwrap(),
                    SkillLookup::Found(_)
                ),
                "{name}"
            );
        }
        assert!(matches!(
            lookup(&storage, &ctx, "skills/other/SKILL.md")
                .await
                .unwrap(),
            SkillLookup::Unknown { .. }
        ));
    }

    #[tokio::test]
    async fn an_unknown_skill_names_the_skills_that_exist_and_only_skills() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        put(
            &storage,
            &ctx,
            global(&ctx),
            "zeta",
            "skill",
            "b",
            MemoryState::Active,
        )
        .await;
        put(
            &storage,
            &ctx,
            global(&ctx),
            "alpha",
            "skill",
            "b",
            MemoryState::Active,
        )
        .await;
        put(
            &storage,
            &ctx,
            global(&ctx),
            "not-a-skill",
            "tag",
            "b",
            MemoryState::Active,
        )
        .await;
        match lookup(&storage, &ctx, "missing").await.unwrap() {
            SkillLookup::Unknown { asked, known } => {
                assert_eq!(asked, "missing");
                assert_eq!(known, vec!["alpha".to_string(), "zeta".to_string()]);
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_known_list_is_bounded() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        for i in 0..(MAX_KNOWN_LISTED + 10) {
            put(
                &storage,
                &ctx,
                global(&ctx),
                &format!("s{i:03}"),
                "skill",
                "b",
                MemoryState::Active,
            )
            .await;
        }
        match lookup(&storage, &ctx, "missing").await.unwrap() {
            SkillLookup::Unknown { known, .. } => assert_eq!(known.len(), MAX_KNOWN_LISTED),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_retracted_skill_is_not_served() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        put(
            &storage,
            &ctx,
            global(&ctx),
            "gone",
            "skill",
            "b",
            MemoryState::Unavailable,
        )
        .await;
        assert!(matches!(
            lookup(&storage, &ctx, "gone").await.unwrap(),
            SkillLookup::Unknown { .. }
        ));
    }

    #[tokio::test]
    async fn a_skill_outside_the_tenant_global_session_is_not_served() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        put(
            &storage,
            &ctx,
            Uuid::new_v4(),
            "private-notes",
            "skill",
            "b",
            MemoryState::Active,
        )
        .await;
        assert!(matches!(
            lookup(&storage, &ctx, "private-notes").await.unwrap(),
            SkillLookup::Unknown { .. }
        ));
    }

    #[test]
    fn the_body_is_bounded_on_characters_not_bytes() {
        let long = "é".repeat(5_000);
        assert_eq!(bounded(&long, 999_999).chars().count(), MAX_BODY_CHARS);
        assert_eq!(bounded(&long, 1).chars().count(), MIN_BODY_CHARS);
        assert_eq!(bounded("short", 1_024), "short");
    }

    #[tokio::test]
    async fn seeding_adds_what_is_missing_and_is_idempotent() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        let seeds = [SeedSkill {
            slug: "one",
            title: "One",
            summary: "s",
            body: "b",
            tags: &["skill"],
        }];
        assert_eq!(seed(&storage, &ctx, &seeds).await.unwrap(), 1);
        assert_eq!(seed(&storage, &ctx, &seeds).await.unwrap(), 0);
        assert!(matches!(
            lookup(&storage, &ctx, "one").await.unwrap(),
            SkillLookup::Found(_)
        ));
    }

    #[tokio::test]
    async fn seeding_never_overwrites_a_skill_a_person_edited() {
        let (storage, ctx) = (MockStorage::new(), ctx());
        put(
            &storage,
            &ctx,
            global(&ctx),
            "one",
            "skill",
            "edited by a person",
            MemoryState::Active,
        )
        .await;
        let seeds = [SeedSkill {
            slug: "one",
            title: "One",
            summary: "s",
            body: "factory text",
            tags: &["skill"],
        }];
        assert_eq!(seed(&storage, &ctx, &seeds).await.unwrap(), 0);
        match lookup(&storage, &ctx, "one").await.unwrap() {
            SkillLookup::Found(record) => assert_eq!(record.body, "edited by a person"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn the_bundled_overview_skill_states_the_contract_the_phone_enforces() {
        let skill = BUNDLED
            .iter()
            .find(|s| s.slug == OVERVIEW_ASSEMBLYSCRIPT)
            .expect("seeded");
        assert!(skill.tags.contains(&"skill"));
        for word in [
            "status",
            "attention",
            "sessions",
            "activity",
            "quickActions",
            "blueprints",
            "approvals",
            "memory",
            "runtimes",
            "work",
            "at most once",
        ] {
            assert!(skill.body.contains(word), "seed omits {word}");
        }
    }
}
