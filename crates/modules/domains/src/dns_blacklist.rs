//! The domain blacklist: names no hosting account may add (T21.05).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/dns/blacklist` | `admin.domains.read` |
//! | POST | `/api/v1/admin/dns/blacklist` | `admin.domains.manage` |
//! | DELETE | `/api/v1/admin/dns/blacklist` | `admin.domains.manage` |
//!
//! A rule closes one name (`exact`) or a name and every name below it (`suffix`: `gov.bd`
//! closes `gov.bd` and `x.gov.bd`, not `xgov.bd`). Many names may be added at once, separated
//! by commas, spaces or line breaks; a name written as `*.example.org` is a `suffix` rule for
//! `example.org`, any other takes the `match` of the request. Adding says which domains on the
//! panel a new rule closes; they are left as they are.
//!
//! Every way a domain is added (an account's own, an administrator's, an import) is checked
//! against the list and answers 422 `domain_blocked` without the reason. The panel's own names
//! (its name servers, its nodes' hostnames) are always closed, and so are the entries of the
//! older `blocked_domains` setting.

use axum::{Json, Router, extract::State, routing::get};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::domain_blacklist::{self as store, Rule};
use builtpanel_domain::Blocklist;
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{
    Require,
    permissions::{DomainsManage, DomainsRead},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{DomainsState, internal};

/// Most names one request adds.
const MAX_NAMES: usize = 200;
/// Most domains named per rule when telling what a new rule closes.
const MAX_HOSTED: i64 = 20;

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new().route(
        "/api/v1/admin/dns/blacklist",
        get(list).post(add).delete(remove),
    )
}

/// One rule.
#[derive(Debug, Serialize, ToSchema)]
pub struct BlacklistRule {
    /// Id.
    pub id: Uuid,
    /// The name, lower-case ASCII.
    #[schema(example = "example.org")]
    pub name: String,
    /// `exact` (this name) or `suffix` (this name and every name below it).
    #[serde(rename = "match")]
    pub r#match: String,
    /// Why, for administrators.
    pub reason: String,
    /// When it was added (Unix seconds).
    pub created_at: i64,
}

impl From<Rule> for BlacklistRule {
    fn from(r: Rule) -> Self {
        Self {
            id: r.id,
            name: r.name,
            r#match: r.r#match,
            reason: r.reason,
            created_at: r.created_at,
        }
    }
}

/// Every rule.
#[derive(Debug, Serialize, ToSchema)]
pub struct BlacklistList {
    /// By name.
    pub items: Vec<BlacklistRule>,
}

/// Rules to add.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddBlacklist {
    /// 1 to 200 names, separated by commas, spaces or line breaks. `*.example.org` is a
    /// `suffix` rule for `example.org`.
    #[schema(example = "bank.example, *.gov.example")]
    pub names: String,
    /// For names without `*.`: `exact` (default) or `suffix`.
    #[serde(rename = "match")]
    pub r#match: Option<String>,
    /// Why (at most 500 characters).
    #[serde(default)]
    pub reason: String,
}

/// Domains on the panel a new rule closes.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostedMatch {
    /// The rule's name.
    pub name: String,
    /// Up to 20 domains it closes; they are not touched.
    pub domains: Vec<String>,
}

/// What adding did.
#[derive(Debug, Serialize, ToSchema)]
pub struct BlacklistAdded {
    /// The rules added.
    pub added: Vec<BlacklistRule>,
    /// How many were on the list already.
    pub existing: usize,
    /// Rules that close domains already on the panel.
    pub hosted: Vec<HostedMatch>,
}

/// Rules to delete.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BlacklistIds {
    /// 1 to 500 rule ids.
    pub ids: Vec<Uuid>,
}

/// What deleting did.
#[derive(Debug, Serialize, ToSchema)]
pub struct BlacklistRemoved {
    /// The names of the rules deleted.
    pub names: Vec<String>,
}

/// Reads the names of a request: each as (name, `exact` or `suffix`), no repeats.
fn parse_names(text: &str, default: &'static str) -> Result<Vec<(String, &'static str)>, AppError> {
    let mut out: Vec<(String, &'static str)> = Vec::new();
    for raw in text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|e| !e.is_empty())
    {
        let (entry, kind) = match raw.strip_prefix("*.") {
            Some(rest) => (rest, "suffix"),
            None => (raw, default),
        };
        let name = Blocklist::new([entry])
            .ok()
            .and_then(|list| list.entries().first().cloned())
            .filter(|n| {
                n.len() <= 253
                    && n.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            })
            .ok_or_else(|| {
                AppError::validation(vec![FieldError::new(
                    "names",
                    "invalid_name",
                    format!("{raw} is not a domain name."),
                )])
            })?;
        if !out.iter().any(|(n, k)| *n == name && *k == kind) {
            out.push((name, kind));
        }
    }
    if out.is_empty() || out.len() > MAX_NAMES {
        return Err(AppError::validation(vec![FieldError::new(
            "names",
            "out_of_range",
            "Give 1 to 200 names.",
        )]));
    }
    Ok(out)
}

/// Every rule of the blacklist.
#[utoipa::path(
    get,
    path = "/api/v1/admin/dns/blacklist",
    tag = "domains",
    operation_id = "adminListDomainBlacklist",
    security(("session" = [])),
    responses(
        (status = 200, description = "Every rule, by name", body = BlacklistList),
        (status = 403, description = "`permission_denied` (needs admin.domains.read)", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
) -> Result<Json<BlacklistList>, AppError> {
    let items = store::list(&state.db)
        .await
        .map_err(internal)?
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(Json(BlacklistList { items }))
}

/// Add names to the blacklist.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/blacklist",
    tag = "domains",
    operation_id = "adminAddDomainBlacklist",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = AddBlacklist,
    responses(
        (status = 200, description = "Added; domains already on the panel that a rule closes are listed, not touched", body = BlacklistAdded),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "`invalid_name`, no names or more than 200, an unknown `match`, a reason too long", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn add(
    State(state): State<DomainsState>,
    Require(who, _): Require<DomainsManage>,
    Json(req): Json<AddBlacklist>,
) -> Result<Json<BlacklistAdded>, AppError> {
    let default = match req.r#match.as_deref() {
        None | Some("exact") => "exact",
        Some("suffix") => "suffix",
        Some(_) => {
            return Err(AppError::validation(vec![FieldError::new(
                "match",
                "invalid",
                "One of exact, suffix.",
            )]));
        }
    };
    let reason = req.reason.trim();
    if reason.chars().count() > 500 {
        return Err(AppError::validation(vec![FieldError::new(
            "reason",
            "too_long",
            "At most 500 characters.",
        )]));
    }
    let names = parse_names(&req.names, default)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let added = store::add(&mut tx, &names, reason, who.account_id())
        .await
        .map_err(internal)?;
    if !added.is_empty() {
        builtpanel_audit::insert(
            &mut *tx,
            &AuditEntry::new("dns.blacklist_added", Outcome::Success)
                .actor(who.account_id())
                .metadata(serde_json::json!({
                    "rules": added.iter().map(|r| format!("{} ({})", r.name, r.r#match)).collect::<Vec<_>>(),
                    "reason": reason,
                })),
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    let mut hosted = Vec::new();
    for rule in &added {
        let domains = store::hosted_matches(&state.db, &rule.name, &rule.r#match, MAX_HOSTED)
            .await
            .map_err(internal)?;
        if !domains.is_empty() {
            hosted.push(HostedMatch {
                name: rule.name.clone(),
                domains,
            });
        }
    }
    Ok(Json(BlacklistAdded {
        existing: names.len() - added.len(),
        added: added.into_iter().map(Into::into).collect(),
        hosted,
    }))
}

/// Delete rules from the blacklist.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/dns/blacklist",
    tag = "domains",
    operation_id = "adminDeleteDomainBlacklist",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = BlacklistIds,
    responses(
        (status = 200, description = "Deleted; ids that are not rules are left out", body = BlacklistRemoved),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "No ids, or more than 500", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn remove(
    State(state): State<DomainsState>,
    Require(who, _): Require<DomainsManage>,
    Json(req): Json<BlacklistIds>,
) -> Result<Json<BlacklistRemoved>, AppError> {
    if req.ids.is_empty() || req.ids.len() > 500 {
        return Err(AppError::validation(vec![FieldError::new(
            "ids",
            "out_of_range",
            "Name 1 to 500 rules.",
        )]));
    }
    let mut tx = state.db.begin().await.map_err(internal)?;
    let names = store::delete(&mut tx, &req.ids).await.map_err(internal)?;
    if !names.is_empty() {
        builtpanel_audit::insert(
            &mut *tx,
            &AuditEntry::new("dns.blacklist_removed", Outcome::Success)
                .actor(who.account_id())
                .metadata(serde_json::json!({ "names": names })),
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(BlacklistRemoved { names }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn names_are_split_lowered_and_star_means_below() {
        let got = parse_names("Bank.Example, *.gov.example\nbank.example  x.org", "exact").unwrap();
        assert_eq!(
            got,
            [
                ("bank.example".to_owned(), "exact"),
                ("gov.example".to_owned(), "suffix"),
                ("x.org".to_owned(), "exact"),
            ]
        );
        assert_eq!(
            parse_names("bücher.example", "suffix").unwrap()[0].0,
            "xn--bcher-kva.example"
        );
        assert!(parse_names("not a_name!", "exact").is_err());
        assert!(parse_names(" , ", "exact").is_err());
    }
}
