//! Each zone on each server of the DNS cluster (T21.07).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/dns/cluster/zones` | `admin.domains.read` |
//! | POST | `/api/v1/admin/dns/cluster/zones/resync` | `admin.domains.manage` |
//!
//! Every enabled server is asked which zones it has and their SOA serials; that is compared with
//! what the panel pushed there. A zone on a server is:
//!
//! - `ok`: the server has the panel's latest, with the serial it reported after the push;
//! - `missing`: the server does not have the zone;
//! - `behind`: the server does not have the latest yet (the sync pushes it);
//! - `error`: the server refused the zone (`last_error` says why);
//! - `changed`: the zone was changed on the server itself (its serial is not the one it
//!   reported after the panel's push);
//! - `unknown`: the server did not answer.
//!
//! Each server counts its own serials, so serials are compared per server, not between servers.
//! A resync pushes the zones named to one server (or to every enabled server) now and keeps the
//! serials they report after it.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::{get, post},
};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::dns_servers::{self as store, ZoneOnServer};
use builtpanel_dns::cluster::{CHECK_WAIT, ClusterSync, open_key};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{
    Require,
    permissions::{DomainsManage, DomainsRead},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{
    DomainsState,
    dns_admin::{check_zone_ids, number},
    internal,
};

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new()
        .route("/api/v1/admin/dns/cluster/zones", get(list))
        .route("/api/v1/admin/dns/cluster/zones/resync", post(resync))
}

/// Filters and paging.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ClusterZoneQuery {
    /// Entries per page, 1..=200 (default 50).
    pub limit: Option<String>,
    /// Entries to skip (default 0).
    pub offset: Option<String>,
    /// Text to find in the zone's name.
    pub q: Option<String>,
    /// `true`: only zones that are not `ok` on every server.
    pub mismatch_only: Option<bool>,
}

/// A server, and whether it answered.
#[derive(Debug, Serialize, ToSchema)]
pub struct ClusterZoneServer {
    /// The server's id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// It answered with its zones.
    pub reachable: bool,
    /// Why not.
    pub error: Option<String>,
}

/// One zone on one server.
#[derive(Debug, Serialize, ToSchema)]
pub struct ZoneServerState {
    /// The server.
    pub server_id: Uuid,
    /// `ok`, `missing`, `behind`, `error`, `changed` or `unknown`.
    pub state: String,
    /// Its serial on the server now.
    pub serial: Option<u32>,
    /// The serial the server reported after the panel's last push.
    pub pushed_serial: Option<i64>,
    /// Why the server refused it.
    pub last_error: Option<String>,
}

/// One zone on every server.
#[derive(Debug, Serialize, ToSchema)]
pub struct ClusterZone {
    /// The zone's id.
    pub zone_id: Uuid,
    /// Its name.
    pub name: String,
    /// It is not `ok` on some server.
    pub mismatch: bool,
    /// By server, in the order of `servers`.
    pub servers: Vec<ZoneServerState>,
}

/// A page of zones on the cluster's servers.
#[derive(Debug, Serialize, ToSchema)]
pub struct ClusterZoneList {
    /// The enabled servers.
    pub servers: Vec<ClusterZoneServer>,
    /// The zones, by name.
    pub items: Vec<ClusterZone>,
    /// Zones that match the filters.
    pub total: usize,
    /// Zones that are not `ok` on some server (whatever the filters).
    pub mismatched: usize,
}

/// Zones to push again.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResyncClusterZones {
    /// 1 to 500 zones.
    pub zone_ids: Vec<Uuid>,
    /// Only to this server; left out, to every enabled server.
    pub server_id: Option<Uuid>,
}

/// What a resync did.
#[derive(Debug, Serialize, ToSchema)]
pub struct ClusterResyncDone {
    /// Zones pushed.
    pub pushed: usize,
    /// Pushes that failed (the sync tries again).
    pub failed: usize,
}

/// The state of a zone on a server: `on_server` is `None` when the server did not answer,
/// `Some(None)` when it does not have the zone, `Some(Some(serial))` when it does.
fn state_of(on_server: Option<Option<u32>>, known: Option<&ZoneOnServer>) -> &'static str {
    match on_server {
        None => "unknown",
        Some(None) => "missing",
        Some(Some(serial)) => match known {
            Some(k) if k.status == "error" => "error",
            Some(k) if k.current => match k.serial {
                Some(pushed) if pushed != i64::from(serial) => "changed",
                _ => "ok",
            },
            _ => "behind",
        },
    }
}

/// Each zone on each enabled server of the cluster.
#[utoipa::path(
    get,
    path = "/api/v1/admin/dns/cluster/zones",
    tag = "domains",
    operation_id = "adminListClusterZones",
    security(("session" = [])),
    params(ClusterZoneQuery),
    responses(
        (status = 200, description = "A page of zones with their state on every enabled server", body = ClusterZoneList),
        (status = 403, description = "`permission_denied` (needs admin.domains.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid paging or filter", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
    Query(q): Query<ClusterZoneQuery>,
) -> Result<Json<ClusterZoneList>, AppError> {
    let mut errors = Vec::new();
    let limit = number(&mut errors, "limit", q.limit.as_deref(), 50, 200, 1);
    let offset = number(&mut errors, "offset", q.offset.as_deref(), 0, 10_000_000, 0);
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if search.is_some_and(|s| s.chars().count() > 100) {
        errors.push(FieldError::new("q", "too_long", "At most 100 characters."));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }

    // What each enabled server has.
    let mut servers = Vec::new();
    let mut held: Vec<Option<HashMap<String, u32>>> = Vec::new();
    for server in store::list(&state.db)
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|s| s.enabled)
    {
        let key = store::sealed_key(&state.db, server.id)
            .await
            .map_err(internal)?
            .and_then(|sealed| open_key(&state.master_key, server.id, &sealed));
        let answer = match key {
            None => Err("its API key cannot be opened".to_owned()),
            Some(key) => {
                let provider = state
                    .dns_factory
                    .provider(&server.api_url, &server.server_id, key);
                match tokio::time::timeout(CHECK_WAIT, provider.zone_serials()).await {
                    Ok(Ok(zones)) => Ok(zones.into_iter().collect::<HashMap<_, _>>()),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err("no answer in time".to_owned()),
                }
            }
        };
        servers.push(ClusterZoneServer {
            id: server.id,
            name: server.name,
            reachable: answer.is_ok(),
            error: answer.as_ref().err().cloned(),
        });
        held.push(answer.ok());
    }
    let known: HashMap<(Uuid, Uuid), ZoneOnServer> = store::zones_on_servers(&state.db)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|k| ((k.zone_id, k.server_id), k))
        .collect();

    let zones: Vec<ClusterZone> = store::panel_zones(&state.db, search)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|zone| {
            let states: Vec<ZoneServerState> = servers
                .iter()
                .zip(&held)
                .map(|(server, has)| {
                    let on_server = has.as_ref().map(|m| m.get(&zone.name).copied());
                    let k = known.get(&(zone.id, server.id));
                    ZoneServerState {
                        server_id: server.id,
                        state: state_of(on_server, k).to_owned(),
                        serial: on_server.flatten(),
                        pushed_serial: k.and_then(|k| k.serial),
                        last_error: k.and_then(|k| k.last_error.clone()),
                    }
                })
                .collect();
            ClusterZone {
                zone_id: zone.id,
                name: zone.name,
                mismatch: states.iter().any(|s| s.state != "ok"),
                servers: states,
            }
        })
        .collect();
    let mismatched = zones.iter().filter(|z| z.mismatch).count();
    let chosen: Vec<ClusterZone> = zones
        .into_iter()
        .filter(|z| !q.mismatch_only.unwrap_or(false) || z.mismatch)
        .collect();
    let total = chosen.len();
    let items = chosen
        .into_iter()
        .skip(usize::try_from(offset).unwrap_or(0))
        .take(usize::try_from(limit).unwrap_or(50))
        .collect();
    Ok(Json(ClusterZoneList {
        servers,
        items,
        total,
        mismatched,
    }))
}

/// Pushes zones again now, to one server or to every enabled server.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/cluster/zones/resync",
    tag = "domains",
    operation_id = "adminResyncClusterZones",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = ResyncClusterZones,
    responses(
        (status = 200, description = "Pushed; failures are tried again by the sync", body = ClusterResyncDone),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such server", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "No zones, or more than 500", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn resync(
    State(state): State<DomainsState>,
    Require(who, _): Require<DomainsManage>,
    Json(req): Json<ResyncClusterZones>,
) -> Result<Json<ClusterResyncDone>, AppError> {
    check_zone_ids(&req.zone_ids)?;
    let targets: Vec<Uuid> = match req.server_id {
        Some(id) => {
            store::get(&state.db, id)
                .await
                .map_err(internal)?
                .ok_or_else(|| AppError::not_found("DNS server"))?;
            vec![id]
        }
        None => store::list(&state.db)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|s| s.enabled)
            .map(|s| s.id)
            .collect(),
    };
    let mut tx = state.db.begin().await.map_err(internal)?;
    store::mark_behind(&mut tx, req.server_id, &req.zone_ids)
        .await
        .map_err(internal)?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.cluster_resync", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "zones": req.zone_ids.len(),
                "server_id": req.server_id,
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    let nameservers = crate::nameservers::configured(&state.settings, &state.db)
        .await
        .unwrap_or_default();
    let sync = ClusterSync::new(
        state.db.clone(),
        state.master_key.clone(),
        state.dns_factory.clone(),
        Arc::new(nameservers),
    );
    let mut done = ClusterResyncDone {
        pushed: 0,
        failed: 0,
    };
    for id in targets {
        let stats = sync.sync_one(id).await;
        done.pushed += stats.pushed;
        done.failed += stats.failed;
    }
    Ok(Json(done))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(status: &str, current: bool, serial: Option<i64>) -> ZoneOnServer {
        ZoneOnServer {
            zone_id: Uuid::nil(),
            server_id: Uuid::nil(),
            status: status.to_owned(),
            current,
            serial,
            last_error: None,
        }
    }

    #[test]
    fn a_zone_on_a_server_is_compared_with_what_the_panel_pushed_there() {
        let ok = known("active", true, Some(5));
        assert_eq!(state_of(None, Some(&ok)), "unknown");
        assert_eq!(state_of(Some(None), Some(&ok)), "missing");
        assert_eq!(state_of(Some(Some(5)), Some(&ok)), "ok");
        assert_eq!(state_of(Some(Some(9)), Some(&ok)), "changed");
        assert_eq!(
            state_of(Some(Some(5)), Some(&known("active", true, None))),
            "ok"
        );
        assert_eq!(
            state_of(Some(Some(5)), Some(&known("pending", false, Some(5)))),
            "behind"
        );
        assert_eq!(
            state_of(Some(Some(5)), Some(&known("error", false, Some(5)))),
            "error"
        );
        assert_eq!(state_of(Some(Some(5)), None), "behind");
    }
}
