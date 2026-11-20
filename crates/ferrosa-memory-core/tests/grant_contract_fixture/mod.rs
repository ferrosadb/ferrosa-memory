//! Parsing of `fixtures/memory-tenant-grants-v1.parity.json`, shared by the
//! hermetic parity test and the live round-trip.
//!
//! The fixture is a copy of ferrosa-dbaas
//! `crates/dbaas-cql-client/tests/fixtures/memory-tenant-grants-v1.parity.json`
//! (D1 PR #196; byte-identical on dbaas main at 2bfec45, v0.10.1, after #203).
//! Do not edit it here: change
//! it in ferrosa-dbaas and copy it over, so both repos test the same cases.
#![allow(dead_code)]

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use ferrosa_memory_core::control_plane_grants::TenantRight;
use ferrosa_memory_core::grant_contract::{
    AccessBasis, ActorStanding, ContractGrantRow, ContractTenantRow, GRANT_CONTRACT_NAME, OrgRole,
};
use serde_json::Value;
use uuid::Uuid;

pub const FIXTURE: &str = include_str!("../fixtures/memory-tenant-grants-v1.parity.json");

/// Symbolic fixture ids → UUIDs. [`Ids::fixture`] uses the file's own ids;
/// [`Ids::fresh`] gives every name a new UUID, for writing a case to a live
/// cluster without colliding with another case.
pub struct Ids(HashMap<String, Uuid>);

impl Ids {
    pub fn fixture(fixture: &Value) -> Self {
        Self(
            fixture["ids"]
                .as_object()
                .expect("ids")
                .iter()
                .map(|(name, id)| {
                    (
                        name.clone(),
                        Uuid::parse_str(id.as_str().expect("id")).expect("uuid"),
                    )
                })
                .collect(),
        )
    }

    pub fn fresh(fixture: &Value) -> Self {
        Self(
            fixture["ids"]
                .as_object()
                .expect("ids")
                .keys()
                .map(|name| (name.clone(), Uuid::new_v4()))
                .collect(),
        )
    }

    pub fn uuid(&self, name: &str) -> Uuid {
        *self
            .0
            .get(name)
            .unwrap_or_else(|| panic!("unknown fixture id {name}"))
    }

    pub fn opt(&self, value: &Value) -> Option<Uuid> {
        value.as_str().map(|name| self.uuid(name))
    }

    /// `org/admin` → `<org uuid>/admin`; `user` → `<user uuid>`.
    pub fn principal_id(&self, value: &str) -> String {
        match value.split_once('/') {
            Some((org, role)) => format!("{}/{role}", self.uuid(org)),
            None => self.uuid(value).to_string(),
        }
    }
}

pub fn instant(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str().map(|text| {
        DateTime::parse_from_rfc3339(text)
            .expect("rfc3339")
            .with_timezone(&Utc)
    })
}

pub fn load() -> Value {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    assert_eq!(fixture["contract"], GRANT_CONTRACT_NAME);
    fixture
}

pub fn now(fixture: &Value) -> DateTime<Utc> {
    instant(&fixture["now"]).expect("now")
}

pub fn tenant_row(ids: &Ids, value: &Value) -> Option<ContractTenantRow> {
    (!value.is_null()).then(|| ContractTenantRow {
        authority_version: value["authority_version"].as_i64().expect("version"),
        revocation_epoch: value["revocation_epoch"].as_i64().expect("epoch"),
        status: value["status"].as_str().expect("status").to_string(),
        kind: value["kind"].as_str().expect("kind").to_string(),
        owner_org: ids.opt(&value["owner_org"]),
        owner_account: ids.opt(&value["owner_account"]),
        grant_count: i32::try_from(value["grant_count"].as_i64().expect("count")).expect("i32"),
    })
}

pub fn grant_rows(ids: &Ids, value: &Value) -> Vec<ContractGrantRow> {
    value
        .as_array()
        .expect("grants")
        .iter()
        .map(|grant| ContractGrantRow {
            principal_type: grant["principal_type"].as_str().expect("type").to_string(),
            principal_id: ids.principal_id(grant["principal_id"].as_str().expect("id")),
            access_right: grant["access_right"].as_str().expect("right").to_string(),
            expires_at: instant(&grant["expires_at"]),
            authority_version: grant["authority_version"].as_i64().expect("version"),
        })
        .collect()
}

pub fn standing(ids: &Ids, value: &Value) -> ActorStanding {
    let mut standing =
        ActorStanding::account(ids.uuid(value["account"].as_str().expect("account")));
    if let Some(roles) = value["org_roles"].as_object() {
        for (org, held) in roles {
            let role = OrgRole::parse(held.as_str().expect("role")).expect("known role");
            standing.org_roles.insert(ids.uuid(org), role);
        }
    }
    for group in value["groups"].as_array().into_iter().flatten() {
        standing
            .groups
            .insert(ids.uuid(group.as_str().expect("group")));
    }
    for domain in value["security_domains"].as_array().into_iter().flatten() {
        standing
            .security_domains
            .insert(ids.uuid(domain.as_str().expect("domain")));
    }
    standing.platform_admin = value["platform_admin"].as_bool() == Some(true);
    standing
}

/// `Ok(None)` no access, `Ok(Some(..))` access, `Err(code)` a refusal.
pub fn expected(value: &Value) -> Result<Option<(TenantRight, AccessBasis)>, String> {
    if value.is_null() {
        return Ok(None);
    }
    if let Some(code) = value["error"].as_str() {
        return Err(code.to_string());
    }
    let right = TenantRight::parse(value["right"].as_str().expect("right")).expect("known right");
    let basis = AccessBasis::parse(value["basis"].as_str().expect("basis")).expect("known basis");
    Ok(Some((right, basis)))
}

/// Whether the case's access must be audited before it is served; an absent
/// `audit` is `false`, any other non-boolean value is a fixture error.
pub fn expected_audit(value: &Value) -> bool {
    match &value["audit"] {
        Value::Null => false,
        Value::Bool(audit) => *audit,
        other => panic!("expect.audit must be a boolean, got {other}"),
    }
}
