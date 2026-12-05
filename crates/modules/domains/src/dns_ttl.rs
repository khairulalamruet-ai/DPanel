//! The time to live of many zones at once (T21.02).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | POST | `/api/v1/admin/dns/ttl/preview` | `admin.domains.read` |
//! | POST | `/api/v1/admin/dns/ttl` | `admin.domains.manage`, sudo mode |
//!
//! A new TTL (60 to 86400 seconds) for the records of every zone, or of the zones named;
//! optionally only records of some types (`A`, `AAAA`, ...) or only those whose TTL is a given
//! number now. The preview says how many zones and records would change (records that have the
//! TTL already do not count) and changes nothing; applying does the same in one transaction,
//! marks the zones changed so the sync pushes them (the DNS server raises their serial), and
//! may also give every line of the default template the new TTL, so new zones start with it.
//! One zone's TTL is set the same way, naming that zone.

use axum::{Json, Router, extract::State, routing::post};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::dns::{self as store, TtlFilter};
use builtpanel_domain::DnsRecordType;
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{
    Require, RequireRecent,
    permissions::{DomainsManage, DomainsRead},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{DomainsState, dns_admin::MAX_ZONES, internal};

/// The TTLs that may be set.
const TTL_RANGE: std::ops::RangeInclusive<u32> = 60..=86_400;

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new()
        .route("/api/v1/admin/dns/ttl/preview", post(preview))
        .route("/api/v1/admin/dns/ttl", post(apply))
}

/// A TTL change.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TtlChange {
    /// The new TTL in seconds, 60 to 86400.
    #[schema(example = 3600)]
    pub ttl: u32,
    /// Only these zones (1 to 500); left out, every zone.
    pub zone_ids: Option<Vec<Uuid>>,
    /// Only records of these types (`A`, `AAAA`, `CNAME`, `MX`, `TXT`, `SRV`, `CAA`, `NS`).
    pub types: Option<Vec<String>>,
    /// Only records whose TTL is this now.
    pub only_ttl: Option<u32>,
    /// Applying only: give every line of the default template this TTL too.
    #[serde(default)]
    pub update_template: bool,
}

/// What a TTL change touches.
#[derive(Debug, Serialize, ToSchema)]
pub struct TtlPreview {
    /// Zones with at least one record to change.
    pub zones: i64,
    /// Records to change.
    pub records: i64,
}

/// What a TTL change did.
#[derive(Debug, Serialize, ToSchema)]
pub struct TtlApplied {
    /// How many zones changed.
    pub zones: usize,
    /// How many records changed.
    pub records: i64,
    /// Whether the default template got the TTL as well.
    pub template_updated: bool,
}

/// The checked parts of a change.
struct Checked {
    ttl: i32,
    zone_ids: Option<Vec<Uuid>>,
    types: Option<Vec<String>>,
    only_ttl: Option<i32>,
}

impl Checked {
    fn filter(&self) -> TtlFilter<'_> {
        TtlFilter {
            zone_ids: self.zone_ids.as_deref(),
            types: self.types.as_deref(),
            only_ttl: self.only_ttl,
        }
    }
}

fn check(req: &TtlChange) -> Result<Checked, AppError> {
    let mut errors = Vec::new();
    if !TTL_RANGE.contains(&req.ttl) {
        errors.push(FieldError::new(
            "ttl",
            "out_of_range",
            "A TTL from 60 to 86400 seconds.",
        ));
    }
    if let Some(ids) = &req.zone_ids
        && (ids.is_empty() || ids.len() > MAX_ZONES)
    {
        errors.push(FieldError::new(
            "zone_ids",
            "out_of_range",
            "Name 1 to 500 zones, or leave it out for every zone.",
        ));
    }
    let mut types = None;
    if let Some(list) = &req.types {
        let mut parsed = Vec::new();
        for t in list {
            match DnsRecordType::parse(t) {
                Ok(t) => parsed.push(t.as_str().to_owned()),
                Err(_) => errors.push(FieldError::new(
                    "types",
                    "unknown_type",
                    format!("{t} is not a record type here."),
                )),
            }
        }
        if list.is_empty() {
            errors.push(FieldError::new(
                "types",
                "out_of_range",
                "Name at least one type, or leave it out for every type.",
            ));
        }
        types = Some(parsed);
    }
    if req.only_ttl.is_some_and(|t| t > 604_800) {
        errors.push(FieldError::new(
            "only_ttl",
            "out_of_range",
            "Records have a TTL of at most 604800.",
        ));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    Ok(Checked {
        ttl: i32::try_from(req.ttl).unwrap_or(i32::MAX),
        zone_ids: req.zone_ids.clone(),
        types,
        only_ttl: req.only_ttl.map(|t| i32::try_from(t).unwrap_or(i32::MAX)),
    })
}

/// How many zones and records a TTL change would touch.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/ttl/preview",
    tag = "domains",
    operation_id = "adminPreviewDnsTtl",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = TtlChange,
    responses(
        (status = 200, description = "What would change; nothing is changed", body = TtlPreview),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A TTL out of range, an unknown type, no zones or more than 500", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn preview(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
    Json(req): Json<TtlChange>,
) -> Result<Json<TtlPreview>, AppError> {
    let checked = check(&req)?;
    let (zones, records) = store::ttl_change_counts(&state.db, &checked.filter(), checked.ttl)
        .await
        .map_err(internal)?;
    Ok(Json(TtlPreview { zones, records }))
}

/// Set the TTL of many zones' records.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/ttl",
    tag = "domains",
    operation_id = "adminSetDnsTtl",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = TtlChange,
    responses(
        (status = 200, description = "Changed; the sync pushes the zones", body = TtlApplied),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A TTL out of range, an unknown type, no zones or more than 500", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn apply(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<TtlChange>,
) -> Result<Json<TtlApplied>, AppError> {
    let checked = check(&req)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let (zones, records) = store::set_ttl(&mut tx, &checked.filter(), checked.ttl)
        .await
        .map_err(internal)?;
    let template_updated = if req.update_template {
        store::set_default_template_ttl(&mut tx, checked.ttl)
            .await
            .map_err(internal)?
    } else {
        false
    };
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.ttl_changed", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "ttl": checked.ttl,
                "types": checked.types,
                "only_ttl": checked.only_ttl,
                "all_zones": checked.zone_ids.is_none(),
                "zones": zones.len(),
                "records": records,
                "first_zones": zones.iter().take(50).collect::<Vec<_>>(),
                "template_updated": template_updated,
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(TtlApplied {
        zones: zones.len(),
        records,
        template_updated,
    }))
}
