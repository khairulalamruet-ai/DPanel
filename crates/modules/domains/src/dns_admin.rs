//! Every DNS zone on the panel, for administrators (T21.01).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/dns/zones` | `admin.domains.read` |
//! | POST | `/api/v1/admin/dns/zones` | `admin.domains.manage`, sudo mode |
//! | DELETE | `/api/v1/admin/dns/zones` | `admin.domains.manage`, sudo mode |
//! | POST | `/api/v1/admin/dns/zones/resync` | `admin.domains.manage` |
//!
//! **The list** has every zone of every hosting account, by name: the account, its node, how
//! many records the zone has and the lowest time to live among them, and how far the DNS server
//! is (`pending`, `active` or `error` with the server's words). Filters: text in the zone's or
//! the account's name, the sync state, one account.
//!
//! **Adding** makes the zone of a main, addon or alias domain that has none (it was deleted
//! here, say), from the default template or the one named, with the domain's addresses. A
//! domain that has a zone is a 409 `zone_exists`; a subdomain, whose records live in its
//! parent's zone, is a 422 `no_zone_for_kind`.
//!
//! **A DNS-only zone** is one for a name that is not a domain of the panel: `name`, the
//! hosting account it belongs to (`tenant_id`) and the IPv4 address (and, if wanted, the IPv6
//! address) the template's records point at, instead of `domain_id`. Nothing else is made: no
//! site, no mail, no certificate. Its records are edited through
//! `/api/v1/admin/dns/zones/{id}/records`, and by the account's owner through
//! `/api/v1/client/dns/zones`. The name must be free: a domain of the panel (409
//! `domain_taken`), another zone (409 `zone_exists`) or a name below a domain or DNS-only zone of
//! another account (409 `domain_owned_by_other`) is refused, and so is a blocked name (422
//! `domain_blocked`). When the account later adds a domain of that name, the domain takes the
//! zone over with its records; another account cannot add it.
//!
//! **Deleting** removes zones and their records; the domains stay, and the DNS server forgets
//! the zones at its next sync. **Resync** has the sync push zones again at once (a zone the
//! server refused is tried again without waiting).

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use builtpanel_audit::{AuditEntry, Outcome};
use std::net::{Ipv4Addr, Ipv6Addr};

use builtpanel_database::{
    dns::{self as store, DnsOnlyClash, ZoneFilter},
    domains,
};
use builtpanel_domain::{DomainKind, Fqdn, TenantStatus};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{
    Require, RequireRecent,
    permissions::{DomainsManage, DomainsRead},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{DomainsState, dns::ZoneOwner, internal};

/// Most entries on one page.
const MAX_LIMIT: i64 = 200;
/// Most zones one request names.
pub(crate) const MAX_ZONES: usize = 500;

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new()
        .route(
            "/api/v1/admin/dns/zones",
            get(list).post(create).delete(delete),
        )
        .route("/api/v1/admin/dns/zones/resync", post(resync))
}

/// Filters and paging of the zone list.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ZoneQuery {
    /// Entries per page, 1..=200 (default 50).
    pub limit: Option<String>,
    /// Entries to skip (default 0).
    pub offset: Option<String>,
    /// Text to find in the zone's name or the account's username.
    pub q: Option<String>,
    /// Only this sync state: `pending`, `active` or `error`.
    pub status: Option<String>,
    /// Only the zones of this hosting account.
    pub tenant_id: Option<Uuid>,
}

/// One zone.
#[derive(Debug, Serialize, ToSchema)]
pub struct ZoneEntry {
    /// The zone's id.
    pub id: Uuid,
    /// The zone's name.
    #[schema(example = "example.com")]
    pub name: String,
    /// The domain it belongs to (its records are edited through it); `null` for a DNS-only zone.
    pub domain_id: Option<Uuid>,
    /// `primary`, `addon` or `alias`; `null` for a DNS-only zone.
    pub domain_kind: Option<String>,
    /// A zone without a domain: only DNS, no site or mail.
    pub dns_only: bool,
    /// The hosting account.
    pub tenant_id: Uuid,
    /// Its system name.
    pub username: String,
    /// The node the account is on.
    pub node_id: Uuid,
    /// How many records the zone has.
    pub records: i64,
    /// The lowest time to live among its records, in seconds (`null` for an empty zone).
    pub min_ttl: Option<i32>,
    /// Whether the zone is signed (has DNSSEC keys).
    pub dnssec: bool,
    /// `pending` (not on the DNS server yet), `active` or `error`.
    pub status: String,
    /// Why the DNS server refused it last.
    pub last_error: Option<String>,
    /// Last change (Unix seconds).
    pub updated_at: i64,
}

/// A page of zones.
#[derive(Debug, Serialize, ToSchema)]
pub struct ZoneList {
    /// The zones on this page.
    pub items: Vec<ZoneEntry>,
    /// How many match in all.
    pub total: i64,
}

/// Zones to work on.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ZoneIds {
    /// 1 to 500 zone ids.
    pub zone_ids: Vec<Uuid>,
}

/// What happened to the zones named.
#[derive(Debug, Serialize, ToSchema)]
pub struct ZonesDone {
    /// The names of the zones it was done to; ids that are not zones are left out.
    pub zones: Vec<String>,
}

/// A zone to make: either `domain_id`, or `name`, `tenant_id` and `ipv4` for a DNS-only zone.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewZone {
    /// A main, addon or alias domain that has no zone.
    pub domain_id: Option<Uuid>,
    /// The template to start from (default: the default template).
    pub template_id: Option<Uuid>,
    /// A DNS-only zone: its name, which is not a domain of the panel.
    #[schema(example = "example.org")]
    pub name: Option<String>,
    /// A DNS-only zone: the hosting account it belongs to.
    pub tenant_id: Option<Uuid>,
    /// A DNS-only zone: the IPv4 address the template's records point at.
    #[schema(example = "192.0.2.10")]
    pub ipv4: Option<String>,
    /// A DNS-only zone: an IPv6 address for them too.
    pub ipv6: Option<String>,
}

/// The zone made.
#[derive(Debug, Serialize, ToSchema)]
pub struct ZoneCreated {
    /// The zone's id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// How many records it got from the template.
    pub records: usize,
    /// When the template no longer renders (its rules changed), why the zone is empty.
    pub template_error: Option<String>,
}

pub(crate) fn number(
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

pub(crate) fn check_zone_ids(ids: &[Uuid]) -> Result<(), AppError> {
    if ids.is_empty() || ids.len() > MAX_ZONES {
        return Err(AppError::validation(vec![FieldError::new(
            "zone_ids",
            "out_of_range",
            "Name 1 to 500 zones.",
        )]));
    }
    Ok(())
}

/// Every zone, by name.
#[utoipa::path(
    get,
    path = "/api/v1/admin/dns/zones",
    tag = "domains",
    operation_id = "adminListDnsZones",
    security(("session" = [])),
    params(ZoneQuery),
    responses(
        (status = 200, description = "A page of zones", body = ZoneList),
        (status = 403, description = "`permission_denied` (needs admin.domains.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid paging or filter", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
    Query(q): Query<ZoneQuery>,
) -> Result<Json<ZoneList>, AppError> {
    let mut errors = Vec::new();
    let limit = number(&mut errors, "limit", q.limit.as_deref(), 50, MAX_LIMIT, 1);
    let offset = number(&mut errors, "offset", q.offset.as_deref(), 0, 10_000_000, 0);
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if search.is_some_and(|s| s.chars().count() > 100) {
        errors.push(FieldError::new("q", "too_long", "At most 100 characters."));
    }
    let status = q.status.as_deref().filter(|s| !s.is_empty());
    if status.is_some_and(|s| !matches!(s, "pending" | "active" | "error")) {
        errors.push(FieldError::new(
            "status",
            "invalid",
            "One of pending, active, error.",
        ));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    let (rows, total) = store::zone_overview(
        &state.db,
        &ZoneFilter {
            search,
            status,
            tenant_id: q.tenant_id,
        },
        limit,
        offset,
    )
    .await
    .map_err(internal)?;
    let items = rows
        .into_iter()
        .map(|r| ZoneEntry {
            id: r.id,
            name: r.name,
            dns_only: r.domain_id.is_none(),
            domain_id: r.domain_id,
            domain_kind: r.domain_kind,
            tenant_id: r.tenant_id,
            username: r.username,
            node_id: r.node_id,
            records: r.records,
            min_ttl: r.min_ttl,
            dnssec: r.dnssec,
            status: r.status,
            last_error: r.last_error,
            updated_at: r.updated_at,
        })
        .collect();
    Ok(Json(ZoneList { items, total }))
}

/// Make the zone of a domain that has none, or a DNS-only zone.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/zones",
    tag = "domains",
    operation_id = "adminCreateDnsZone",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = NewZone,
    responses(
        (status = 201, description = "Made; the sync puts it on the DNS server", body = ZoneCreated),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain, user or template", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`zone_exists`; for a DNS-only zone also `domain_taken`, `domain_owned_by_other` or `tenant_unavailable`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "`no_zone_for_kind` (a subdomain's records live in its parent's zone), a missing or invalid field, or `domain_blocked`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn create(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<NewZone>,
) -> Result<(StatusCode, Json<ZoneCreated>), AppError> {
    let Some(domain_id) = req.domain_id else {
        return create_dns_only(&state, &who, req).await;
    };
    if req.name.is_some() || req.tenant_id.is_some() || req.ipv4.is_some() || req.ipv6.is_some() {
        return Err(AppError::validation(vec![FieldError::new(
            "domain_id",
            "either_domain_or_name",
            "Give a domain, or a name, an account and an address for a DNS-only zone; not both.",
        )]));
    }
    let domain = domains::get(&state.db, domain_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::not_found("domain"))?;
    if domain.kind == DomainKind::Sub {
        return Err(AppError::validation(vec![FieldError::new(
            "domain_id",
            "no_zone_for_kind",
            "A subdomain has no zone of its own: its records are in its parent's zone.",
        )]));
    }
    let template = match req.template_id {
        Some(id) => Some(
            store::template(&state.db, id)
                .await
                .map_err(internal)?
                .ok_or_else(|| AppError::not_found("template"))?,
        ),
        None => None,
    };
    let mut tx = state.db.begin().await.map_err(internal)?;
    domains::lock_tenant(&mut tx, domain.tenant_id)
        .await
        .map_err(internal)?;
    if store::domain_has_zone(&mut tx, domain.id)
        .await
        .map_err(internal)?
    {
        return Err(zone_exists());
    }
    let template = match template {
        Some(t) => Some(t),
        None => store::default_template(&mut tx).await.map_err(internal)?,
    };
    let template_name = template.as_ref().map(|t| t.name.clone());
    let (ipv4, ipv6) = builtpanel_database::domain_ips::addresses_of(&mut tx, domain.id)
        .await
        .map_err(internal)?;
    let (zone, records, template_error) = super::dns::zone_from_template(
        &mut tx,
        ZoneOwner::Domain(domain.id),
        &domain.fqdn,
        template,
        ipv4,
        ipv6,
    )
    .await?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.zone_created", Outcome::Success)
            .actor(who.account_id())
            .tenant(domain.tenant_id)
            .target("dns_zone", zone.id)
            .metadata(serde_json::json!({
                "zone": zone.name,
                "template": template_name,
                "records": records,
                "template_error": template_error,
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(|e| {
        if is_unique_violation(&e) {
            zone_exists()
        } else {
            internal(e)
        }
    })?;
    Ok((
        StatusCode::CREATED,
        Json(ZoneCreated {
            id: zone.id,
            name: zone.name,
            records,
            template_error,
        }),
    ))
}

/// Makes a DNS-only zone (see the module documentation).
async fn create_dns_only(
    state: &DomainsState,
    who: &builtpanel_rbac::Principal,
    req: NewZone,
) -> Result<(StatusCode, Json<ZoneCreated>), AppError> {
    let mut errors = Vec::new();
    let required = |errors: &mut Vec<FieldError>, field: &'static str| {
        errors.push(FieldError::new(
            field,
            "required",
            "Needed for a DNS-only zone (or give domain_id).",
        ));
    };
    let fqdn = match req.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        None => {
            required(&mut errors, "name");
            None
        }
        Some(n) => Fqdn::parse(n)
            .map_err(|e| errors.push(FieldError::new("name", e.code(), e.to_string())))
            .ok(),
    };
    if req.tenant_id.is_none() {
        required(&mut errors, "tenant_id");
    }
    let ipv4 = match req.ipv4.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        None => {
            required(&mut errors, "ipv4");
            None
        }
        Some(a) => a
            .parse::<Ipv4Addr>()
            .map_err(|_| {
                errors.push(FieldError::new(
                    "ipv4",
                    "invalid_address",
                    "Not an IPv4 address.",
                ));
            })
            .ok(),
    };
    let ipv6 = match req.ipv6.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        None => None,
        Some(a) => a
            .parse::<Ipv6Addr>()
            .map_err(|_| {
                errors.push(FieldError::new(
                    "ipv6",
                    "invalid_address",
                    "Not an IPv6 address.",
                ));
            })
            .ok(),
    };
    let (Some(fqdn), Some(tenant_id), Some(ipv4), true) =
        (fqdn, req.tenant_id, ipv4, errors.is_empty())
    else {
        return Err(AppError::validation(errors));
    };
    let policy = super::policy(state).await?;
    super::check_allowed(state, &policy, &fqdn, "name").await?;
    let hosting = super::hosting(state, tenant_id).await?;
    if !matches!(
        hosting.tenant.status,
        TenantStatus::Active | TenantStatus::Suspended | TenantStatus::Provisioning
    ) {
        return Err(AppError::conflict(
            "tenant_unavailable",
            "This hosting account is being removed or was never made.",
        ));
    }
    let template = match req.template_id {
        Some(id) => Some(
            store::template(&state.db, id)
                .await
                .map_err(internal)?
                .ok_or_else(|| AppError::not_found("template"))?,
        ),
        None => None,
    };
    let name = fqdn.as_str();
    let mut tx = state.db.begin().await.map_err(internal)?;
    domains::lock_name(&mut tx, &fqdn).await.map_err(internal)?;
    match store::dns_only_clash(&mut tx, tenant_id, name)
        .await
        .map_err(internal)?
    {
        None => {}
        Some(DnsOnlyClash::Domain) => {
            return Err(AppError::conflict(
                "domain_taken",
                "A domain of the panel has this name: make its zone with domain_id.",
            ));
        }
        Some(DnsOnlyClash::Zone) => return Err(zone_exists()),
        Some(DnsOnlyClash::OwnedByOther) => {
            return Err(AppError::conflict(
                "domain_owned_by_other",
                "This name lies below a domain or zone that belongs to another account.",
            ));
        }
    }
    let template = match template {
        Some(t) => Some(t),
        None => store::default_template(&mut tx).await.map_err(internal)?,
    };
    let template_name = template.as_ref().map(|t| t.name.clone());
    let (zone, records, template_error) = super::dns::zone_from_template(
        &mut tx,
        ZoneOwner::Account(tenant_id),
        name,
        template,
        Some(ipv4),
        ipv6,
    )
    .await?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.zone_created", Outcome::Success)
            .actor(who.account_id())
            .tenant(tenant_id)
            .target("dns_zone", zone.id)
            .metadata(serde_json::json!({
                "zone": zone.name,
                "dns_only": true,
                "template": template_name,
                "records": records,
                "template_error": template_error,
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(|e| {
        if is_unique_violation(&e) {
            zone_exists()
        } else {
            internal(e)
        }
    })?;
    Ok((
        StatusCode::CREATED,
        Json(ZoneCreated {
            id: zone.id,
            name: zone.name,
            records,
            template_error,
        }),
    ))
}

fn zone_exists() -> AppError {
    AppError::conflict("zone_exists", "This domain has a zone already.")
}

fn is_unique_violation(e: &builtpanel_database::sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.code().as_deref() == Some("23505"))
}

/// Delete zones (the domains stay).
#[utoipa::path(
    delete,
    path = "/api/v1/admin/dns/zones",
    tag = "domains",
    operation_id = "adminDeleteDnsZones",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = ZoneIds,
    responses(
        (status = 200, description = "Deleted; the DNS server forgets them at its next sync", body = ZonesDone),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "No zones, or more than 500", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn delete(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<ZoneIds>,
) -> Result<Json<ZonesDone>, AppError> {
    check_zone_ids(&req.zone_ids)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let zones = store::delete_zones(&mut tx, &req.zone_ids)
        .await
        .map_err(internal)?;
    if !zones.is_empty() {
        audit_many(&mut tx, who.account_id(), "dns.zones_deleted", &zones).await?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(ZonesDone { zones }))
}

/// Push zones to the DNS server again.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/zones/resync",
    tag = "domains",
    operation_id = "adminResyncDnsZones",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = ZoneIds,
    responses(
        (status = 200, description = "Marked; the sync pushes them within moments", body = ZonesDone),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "No zones, or more than 500", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn resync(
    State(state): State<DomainsState>,
    Require(who, _): Require<DomainsManage>,
    Json(req): Json<ZoneIds>,
) -> Result<Json<ZonesDone>, AppError> {
    check_zone_ids(&req.zone_ids)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let zones = store::mark_changed_many(&mut tx, &req.zone_ids)
        .await
        .map_err(internal)?;
    if !zones.is_empty() {
        audit_many(&mut tx, who.account_id(), "dns.zones_resync", &zones).await?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(ZonesDone { zones }))
}

/// One audit entry for work on many zones: how many, and the first 50 names.
pub(crate) async fn audit_many(
    conn: &mut builtpanel_database::sqlx::PgConnection,
    actor: Uuid,
    action: &'static str,
    zones: &[String],
) -> Result<(), AppError> {
    builtpanel_audit::insert(
        &mut *conn,
        &AuditEntry::new(action, Outcome::Success)
            .actor(actor)
            .metadata(serde_json::json!({
                "count": zones.len(),
                "zones": zones.iter().take(50).collect::<Vec<_>>(),
            })),
    )
    .await
    .map_err(internal)?;
    Ok(())
}
