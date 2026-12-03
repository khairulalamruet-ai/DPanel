//! The panel's certificates at a glance, for administrators (T05.21).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/ssl/certificates` | `admin.domains.read` |
//!
//! Every domain of every hosting account that has its containers, by name, with the
//! certificate its web server holds (or `none` yet): who issued it, until when, its key and the
//! names it covers. Filters: text in the name, the state (`none`, `valid`, `expiring`,
//! `expired`) and the kind (`acme`, `custom`).

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::get,
};
use builtpanel_database::certificates::{self, OverviewFilter};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{Require, permissions::DomainsRead};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{
    DomainsState, internal,
    ssl::{EXPIRING_DAYS, SslView, now},
};

/// Most entries on one page.
const MAX_LIMIT: i64 = 200;

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new().route("/api/v1/admin/ssl/certificates", get(list))
}

/// Filters and paging of the overview.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OverviewQuery {
    /// Entries per page, 1..=200 (default 50).
    pub limit: Option<String>,
    /// Entries to skip (default 0).
    pub offset: Option<String>,
    /// Text to find in the domain's name.
    pub q: Option<String>,
    /// Only this state: `none`, `valid`, `expiring` or `expired`.
    pub state: Option<String>,
    /// Only this kind: `acme` (obtained automatically) or `custom` (uploaded).
    pub kind: Option<String>,
}

/// One domain and its certificate.
#[derive(Debug, Serialize, ToSchema)]
pub struct CertificateEntry {
    /// The domain's id.
    pub domain_id: Uuid,
    /// The domain.
    #[schema(example = "example.com")]
    pub domain: String,
    /// `primary`, `addon`, `sub` or `alias`.
    pub domain_kind: String,
    /// `active` or `suspended`.
    pub domain_status: String,
    /// The hosting account's system name.
    pub username: String,
    /// The node the account is on.
    pub node_id: Uuid,
    /// Its certificate (`state` `none` when it has none yet).
    pub ssl: SslView,
}

/// A page of the overview.
#[derive(Debug, Serialize, ToSchema)]
pub struct CertificateList {
    /// The domains on this page.
    pub items: Vec<CertificateEntry>,
    /// How many match in all.
    pub total: i64,
}

fn number(
    errors: &mut Vec<FieldError>,
    name: &'static str,
    text: Option<&str>,
    default: i64,
    max: i64,
    min: i64,
) -> i64 {
    match text.map(str::trim).filter(|t| !t.is_empty()) {
        None => default,
        Some(t) => match t.parse::<i64>() {
            Ok(n) if (min..=max).contains(&n) => n,
            _ => {
                errors.push(FieldError::new(
                    name,
                    "out_of_range",
                    format!("Expected a number from {min} to {max}."),
                ));
                default
            }
        },
    }
}

/// Every domain with its certificate.
#[utoipa::path(
    get,
    path = "/api/v1/admin/ssl/certificates",
    tag = "domains",
    operation_id = "adminListCertificates",
    security(("session" = [])),
    params(OverviewQuery),
    responses(
        (status = 200, description = "A page of domains and their certificates", body = CertificateList),
        (status = 403, description = "`permission_denied` (needs admin.domains.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid paging or filter", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
    Query(q): Query<OverviewQuery>,
) -> Result<Json<CertificateList>, AppError> {
    let mut errors = Vec::new();
    let limit = number(&mut errors, "limit", q.limit.as_deref(), 50, MAX_LIMIT, 1);
    let offset = number(&mut errors, "offset", q.offset.as_deref(), 0, 10_000_000, 0);
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if search.is_some_and(|s| s.chars().count() > 100) {
        errors.push(FieldError::new("q", "too_long", "At most 100 characters."));
    }
    let state_filter = q.state.as_deref().filter(|s| !s.is_empty());
    if state_filter.is_some_and(|s| !matches!(s, "none" | "valid" | "expiring" | "expired")) {
        errors.push(FieldError::new(
            "state",
            "invalid",
            "One of none, valid, expiring, expired.",
        ));
    }
    let kind = q.kind.as_deref().filter(|s| !s.is_empty());
    if kind.is_some_and(|k| !matches!(k, "acme" | "custom")) {
        errors.push(FieldError::new("kind", "invalid", "One of acme, custom."));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    let (rows, total) = certificates::overview(
        &state.db,
        &OverviewFilter {
            search,
            state: state_filter,
            kind,
            expiring_days: i32::try_from(EXPIRING_DAYS).unwrap_or(14),
        },
        limit,
        offset,
    )
    .await
    .map_err(internal)?;
    let at = now();
    Ok(Json(CertificateList {
        items: rows
            .into_iter()
            .map(|r| CertificateEntry {
                domain_id: r.domain_id,
                domain: r.fqdn,
                domain_kind: r.domain_kind,
                domain_status: r.domain_status,
                username: r.tenant_username,
                node_id: r.node_id,
                ssl: r
                    .certificate
                    .map_or_else(SslView::none, |c| SslView::of(c, at)),
            })
            .collect(),
        total,
    }))
}
