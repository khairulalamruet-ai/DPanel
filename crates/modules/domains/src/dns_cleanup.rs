//! DNS cleanup: where the DNS server and the panel disagree (T21.03).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/dns/cleanup` | `admin.domains.read` |
//! | POST | `/api/v1/admin/dns/cleanup` | `admin.domains.manage`, sudo mode |
//!
//! The report asks the DNS server for its zones and compares, changing nothing:
//!
//! - **`server_only`**: zones the server has and the panel does not (made by hand on the
//!   server, or left behind). Names the panel is still removing are not listed: the sync does
//!   that on its own.
//! - **`orphaned`**: zones in the panel whose hosting account is being deleted or was never
//!   made (`deleting`, `failed`).
//! - **`panel_only`**: zones in the panel the server does not have (not pushed yet, or lost
//!   on the server).
//!
//! Then the administrator chooses: server-only zones are removed from the server (only names
//! that are still not the panel's at that moment; the panel never removes a zone it did not
//! make unless it is chosen), orphaned zones are deleted from the panel, panel-only zones are
//! pushed again. Without a DNS server set up, both answer 409 `dns_not_configured`.

use std::{collections::BTreeSet, sync::Arc};

use axum::{Json, Router, extract::State, routing::get};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::dns as store;
use builtpanel_dns::{DnsError, DnsProvider};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{
    Require, RequireRecent,
    permissions::{DomainsManage, DomainsRead},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{DomainsState, dns_admin::MAX_ZONES, internal};

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new().route("/api/v1/admin/dns/cleanup", get(report).post(apply))
}

/// A zone only the DNS server has.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServerOnlyZone {
    /// Its name.
    #[schema(example = "old.example.com")]
    pub name: String,
}

/// A zone of the panel in the report.
#[derive(Debug, Serialize, ToSchema)]
pub struct PanelZone {
    /// The zone's id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// The hosting account's username.
    pub username: String,
    /// The account's state.
    pub account_status: String,
    /// The zone's sync state (`pending`, `active`, `error`).
    pub status: String,
}

/// Where the DNS server and the panel disagree.
#[derive(Debug, Serialize, ToSchema)]
pub struct CleanupReport {
    /// Zones the server has and the panel does not.
    pub server_only: Vec<ServerOnlyZone>,
    /// Panel zones of accounts that are being deleted or were never made.
    pub orphaned: Vec<PanelZone>,
    /// Panel zones the server does not have.
    pub panel_only: Vec<PanelZone>,
    /// How many zones the server has.
    pub server_zones: usize,
    /// How many zones the panel has.
    pub panel_zones: usize,
}

/// What to clean up.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CleanupRequest {
    /// Names of server-only zones to remove from the DNS server.
    #[serde(default)]
    pub remove_from_server: Vec<String>,
    /// Orphaned zones to delete from the panel.
    #[serde(default)]
    pub delete_zone_ids: Vec<Uuid>,
    /// Panel-only zones to push again.
    #[serde(default)]
    pub resync_zone_ids: Vec<Uuid>,
}

/// What cleaning up did.
#[derive(Debug, Serialize, ToSchema)]
pub struct CleanupDone {
    /// Removed from the DNS server.
    pub removed_from_server: Vec<String>,
    /// Left on the server because they are the panel's (now) or were never there.
    pub skipped: Vec<String>,
    /// Deleted from the panel.
    pub deleted: Vec<String>,
    /// Marked to be pushed again.
    pub resynced: Vec<String>,
}

fn provider(state: &DomainsState) -> Result<Arc<dyn DnsProvider>, AppError> {
    state.dns.clone().ok_or_else(|| {
        AppError::conflict(
            "dns_not_configured",
            "No DNS server is set up (dns.powerdns_url), so there is nothing to compare with.",
        )
    })
}

fn unreachable(e: &DnsError) -> AppError {
    AppError::unavailable(
        "dns_unavailable",
        format!("The DNS server did not answer as expected: {e}"),
    )
}

fn is_gone(tenant_status: &str) -> bool {
    matches!(tenant_status, "deleting" | "failed")
}

/// Compare the DNS server's zones with the panel's.
#[utoipa::path(
    get,
    path = "/api/v1/admin/dns/cleanup",
    tag = "domains",
    operation_id = "adminDnsCleanupReport",
    security(("session" = [])),
    responses(
        (status = 200, description = "Where they disagree; nothing is changed", body = CleanupReport),
        (status = 403, description = "`permission_denied` (needs admin.domains.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`dns_not_configured`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn report(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
) -> Result<Json<CleanupReport>, AppError> {
    let dns = provider(&state)?;
    let server: BTreeSet<String> = dns
        .list_zones()
        .await
        .map_err(|e| unreachable(&e))?
        .into_iter()
        .collect();
    let panel = store::zone_states(&state.db).await.map_err(internal)?;
    let leaving: BTreeSet<String> = store::all_queued_removals(&state.db)
        .await
        .map_err(internal)?
        .into_iter()
        .collect();
    let ours: BTreeSet<&str> = panel.iter().map(|z| z.name.as_str()).collect();
    let server_only = server
        .iter()
        .filter(|n| !ours.contains(n.as_str()) && !leaving.contains(*n))
        .map(|n| ServerOnlyZone { name: n.clone() })
        .collect();
    let view = |z: &store::ZoneState| PanelZone {
        id: z.id,
        name: z.name.clone(),
        username: z.username.clone(),
        account_status: z.tenant_status.clone(),
        status: z.status.clone(),
    };
    let orphaned = panel
        .iter()
        .filter(|z| is_gone(&z.tenant_status))
        .map(view)
        .collect();
    let panel_only = panel
        .iter()
        .filter(|z| !is_gone(&z.tenant_status) && !server.contains(&z.name))
        .map(view)
        .collect();
    Ok(Json(CleanupReport {
        server_only,
        orphaned,
        panel_only,
        server_zones: server.len(),
        panel_zones: panel.len(),
    }))
}

/// Remove, delete and push again what was chosen from the report.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/cleanup",
    tag = "domains",
    operation_id = "adminDnsCleanup",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = CleanupRequest,
    responses(
        (status = 200, description = "Done", body = CleanupDone),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`dns_not_configured`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Nothing chosen, or more than 500 of a kind", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn apply(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<CleanupRequest>,
) -> Result<Json<CleanupDone>, AppError> {
    let total =
        req.remove_from_server.len() + req.delete_zone_ids.len() + req.resync_zone_ids.len();
    if total == 0
        || [
            req.remove_from_server.len(),
            req.delete_zone_ids.len(),
            req.resync_zone_ids.len(),
        ]
        .iter()
        .any(|n| *n > MAX_ZONES)
    {
        return Err(AppError::validation(vec![FieldError::new(
            "remove_from_server",
            "out_of_range",
            "Choose something to clean up, at most 500 of each kind.",
        )]));
    }
    let dns = provider(&state)?;

    // Server-only zones: only names that are still not the panel's, and that the server has.
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    if !req.remove_from_server.is_empty() {
        let server: BTreeSet<String> = dns
            .list_zones()
            .await
            .map_err(|e| unreachable(&e))?
            .into_iter()
            .collect();
        for raw in &req.remove_from_server {
            let name = raw.trim().trim_end_matches('.').to_ascii_lowercase();
            let ours = store::zone_name_exists(&state.db, &name)
                .await
                .map_err(internal)?;
            if ours || !server.contains(&name) {
                skipped.push(name);
                continue;
            }
            dns.delete_zone(&name).await.map_err(|e| unreachable(&e))?;
            removed.push(name);
        }
    }

    // Orphaned zones: only those whose account is gone.
    let mut tx = state.db.begin().await.map_err(internal)?;
    let deleted = if req.delete_zone_ids.is_empty() {
        Vec::new()
    } else {
        let gone: Vec<Uuid> = store::zone_states(&state.db)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|z| is_gone(&z.tenant_status) && req.delete_zone_ids.contains(&z.id))
            .map(|z| z.id)
            .collect();
        store::delete_zones(&mut tx, &gone)
            .await
            .map_err(internal)?
    };
    let resynced = if req.resync_zone_ids.is_empty() {
        Vec::new()
    } else {
        store::mark_changed_many(&mut tx, &req.resync_zone_ids)
            .await
            .map_err(internal)?
    };
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.cleanup", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "removed_from_server": removed,
                "skipped": skipped,
                "deleted": deleted,
                "resynced": resynced.len(),
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(CleanupDone {
        removed_from_server: removed,
        skipped,
        deleted,
        resynced,
    }))
}
