//! A server's host name in the DNS (T21.04).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/nodes/{id}/hostname-record` | `admin.nodes.read` |
//! | POST | `/api/v1/admin/nodes/{id}/hostname-record` | `admin.nodes.manage` |
//!
//! When the host name (`server1.example.com`) falls in a zone of the panel, the panel writes its
//! A and AAAA records there, pointing to the server's main addresses; the zone is pushed again
//! and the DNS server raises its serial. When it does not, nothing is written: the answer says
//! which records to make at the registrar or the outside DNS, and whether the name resolves to
//! the server now. With `follow` on, a new host name (T20.07) gets the records at once and the
//! old name loses those that pointed to the server.

use axum::{
    Json,
    extract::{Path, State},
};
use builtpanel_audit::{AuditEntry, Outcome as AuditOutcome};
use builtpanel_database::host_records::{self as store, Outcome};
use builtpanel_http_kit::{AppError, ProblemDetails};
use builtpanel_rbac::{
    Require,
    permissions::{NodesManage, NodesRead},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    NodesState,
    network::{CHECK_WAIT, node_exists, resolver},
};

/// The zone of the panel the host name falls in.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostnameZone {
    /// The zone's id.
    pub id: Uuid,
    /// The zone's name.
    #[schema(example = "example.com")]
    pub name: String,
    /// The record's name in it (`@` for the zone's own name).
    #[schema(example = "server1")]
    pub record_name: String,
    /// The A records of the host name there now.
    pub a: Vec<String>,
    /// The AAAA records of the host name there now.
    pub aaaa: Vec<String>,
    /// The host name is a CNAME there, so no address record can be written.
    pub cname: bool,
}

/// A record the host name should have.
#[derive(Debug, Serialize, ToSchema)]
pub struct WantedRecord {
    /// The full name.
    #[schema(example = "server1.example.com")]
    pub name: String,
    /// `A` or `AAAA`.
    #[serde(rename = "type")]
    pub rtype: String,
    /// The server's main address.
    pub content: String,
}

/// The host name's records and what the public DNS says.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostnameRecord {
    /// The server's host name; `null` when it has none.
    pub hostname: Option<String>,
    /// The records it should have (the server's main addresses).
    pub wanted: Vec<WantedRecord>,
    /// The zone of the panel it falls in; `null` when there is none, and then the records are
    /// made at the registrar or the outside DNS.
    pub zone: Option<HostnameZone>,
    /// The zone has exactly the wanted records.
    pub up_to_date: bool,
    /// A new host name gets the records at once.
    pub follow: bool,
    /// What the public DNS answers for the name; `null` when it did not answer.
    pub resolves: Option<Vec<String>>,
    /// The public answer includes a main address of the server.
    pub points_here: bool,
    /// What to do, in words.
    pub advice: Vec<String>,
}

/// What to do.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HostnameRecordRequest {
    /// Write the records now (default true).
    pub write: Option<bool>,
    /// Turn following a new host name on or off; left out, it stays as it is.
    pub follow: Option<bool>,
}

/// What writing did, with the state after it.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostnameRecordWritten {
    /// Records were added or replaced (the zone is pushed again).
    pub changed: bool,
    /// The state now.
    pub record: HostnameRecord,
}

async fn hostname(state: &NodesState, id: Uuid) -> Result<Option<String>, AppError> {
    store::hostname(&state.db, id)
        .await
        .map_err(AppError::internal)
}

async fn view(state: &NodesState, id: Uuid) -> Result<HostnameRecord, AppError> {
    let mut conn = state.db.acquire().await.map_err(AppError::internal)?;
    let follow = store::follows(&mut conn, id)
        .await
        .map_err(AppError::internal)?;
    let (v4, v6) = builtpanel_database::node_ips::main_addresses(&mut conn, id)
        .await
        .map_err(AppError::internal)?;
    let mains: Vec<std::net::IpAddr> = v4
        .map(std::net::IpAddr::V4)
        .into_iter()
        .chain(v6.map(std::net::IpAddr::V6))
        .collect();
    let Some(name) = hostname(state, id).await? else {
        return Ok(HostnameRecord {
            hostname: None,
            wanted: Vec::new(),
            zone: None,
            up_to_date: false,
            follow,
            resolves: None,
            points_here: false,
            advice: vec!["The server has no host name yet: give it one first.".to_owned()],
        });
    };
    let wanted: Vec<WantedRecord> = mains
        .iter()
        .map(|ip| WantedRecord {
            name: name.clone(),
            rtype: if ip.is_ipv4() { "A" } else { "AAAA" }.to_owned(),
            content: ip.to_string(),
        })
        .collect();
    let zone = match store::zone_for(&mut conn, &name)
        .await
        .map_err(AppError::internal)?
    {
        Some(z) => {
            let now = store::current(&mut conn, &z)
                .await
                .map_err(AppError::internal)?;
            Some(HostnameZone {
                id: z.zone_id,
                name: z.zone,
                record_name: z.record_name,
                a: now.a,
                aaaa: now.aaaa,
                cname: now.cname,
            })
        }
        None => None,
    };
    drop(conn);
    let has = |rtype: &str, list: &[String]| {
        let want: Vec<&str> = wanted
            .iter()
            .filter(|w| w.rtype == rtype)
            .map(|w| w.content.as_str())
            .collect();
        want.is_empty() || (list.len() == 1 && want == [list[0].as_str()])
    };
    let up_to_date = !wanted.is_empty()
        && zone
            .as_ref()
            .is_some_and(|z| !z.cname && has("A", &z.a) && has("AAAA", &z.aaaa));
    let resolves = tokio::time::timeout(CHECK_WAIT, resolver().addresses(&name))
        .await
        .ok()
        .and_then(Result::ok);
    let points_here = resolves
        .as_ref()
        .is_some_and(|found| found.iter().any(|a| mains.contains(a)));
    let mut advice = Vec::new();
    if wanted.is_empty() {
        advice.push("The server has no main address, so there is nothing to point to.".to_owned());
    }
    match &zone {
        None if !wanted.is_empty() => advice.push(format!(
            "No zone of the panel holds {name}: make these records at the registrar or the DNS that serves its zone."
        )),
        Some(z) if z.cname => advice.push(format!(
            "{name} is a CNAME in the zone {}: remove it before address records can be written.",
            z.name
        )),
        Some(z) if !up_to_date && !wanted.is_empty() => advice.push(format!(
            "The zone {} does not point {name} to the server's main addresses: write the records.",
            z.name
        )),
        _ => {}
    }
    match &resolves {
        None => advice.push(format!(
            "The public DNS did not answer for {name}; it could not be checked."
        )),
        Some(found) if !points_here && !wanted.is_empty() => advice.push(if found.is_empty() {
            format!("{name} does not resolve yet.")
        } else {
            format!(
                "{name} resolves to {}, not to this server (changes can take a while to be seen).",
                found
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }),
        Some(_) => {}
    }
    Ok(HostnameRecord {
        hostname: Some(name),
        wanted,
        zone,
        up_to_date,
        follow,
        resolves: resolves.map(|f| f.iter().map(ToString::to_string).collect()),
        points_here,
        advice,
    })
}

/// The host name's A/AAAA records: in a zone of the panel, or what to make outside.
#[utoipa::path(
    get,
    path = "/api/v1/admin/nodes/{id}/hostname-record",
    tag = "networking",
    operation_id = "adminGetHostnameRecord",
    security(("session" = [])),
    params(("id" = Uuid, Path, description = "The node")),
    responses(
        (status = 200, description = "The records and what the public DNS says", body = HostnameRecord),
        (status = 403, description = "`permission_denied` (needs admin.nodes.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn get_record(
    State(state): State<NodesState>,
    _who: Require<NodesRead>,
    Path(id): Path<Uuid>,
) -> Result<Json<HostnameRecord>, AppError> {
    node_exists(&state, id).await?;
    Ok(Json(view(&state, id).await?))
}

/// Writes the host name's A/AAAA records in its zone of the panel, and turns following a new
/// host name on or off.
#[utoipa::path(
    post,
    path = "/api/v1/admin/nodes/{id}/hostname-record",
    tag = "networking",
    operation_id = "adminWriteHostnameRecord",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The node"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = HostnameRecordRequest,
    responses(
        (status = 200, description = "Done; the zone is pushed again when it changed", body = HostnameRecordWritten),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`no_hostname`, `zone_not_in_panel` (the answer of GET says what to make outside), `no_main_address` or `hostname_is_cname`; nothing is changed", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn write_record(
    State(state): State<NodesState>,
    Require(who, _): Require<NodesManage>,
    Path(id): Path<Uuid>,
    Json(req): Json<HostnameRecordRequest>,
) -> Result<Json<HostnameRecordWritten>, AppError> {
    node_exists(&state, id).await?;
    let name = hostname(&state, id).await?;
    let mut tx = state.db.begin().await.map_err(AppError::internal)?;
    if let Some(on) = req.follow {
        store::set_follow(&mut tx, id, on)
            .await
            .map_err(AppError::internal)?;
    }
    let mut written = None;
    if req.write.unwrap_or(true) {
        let Some(name) = &name else {
            return Err(AppError::conflict(
                "no_hostname",
                "The server has no host name yet: give it one first.",
            ));
        };
        match store::write(&mut tx, id, name)
            .await
            .map_err(AppError::internal)?
        {
            Outcome::Written { zone, changed } => written = Some((zone.zone, changed)),
            Outcome::NoZone => {
                return Err(AppError::conflict(
                    "zone_not_in_panel",
                    format!(
                        "No zone of the panel holds {name}; make its records at the registrar or the DNS that serves it."
                    ),
                ));
            }
            Outcome::NoAddress => {
                return Err(AppError::conflict(
                    "no_main_address",
                    "The server has no main address to point to.",
                ));
            }
            Outcome::Cname(zone) => {
                return Err(AppError::conflict(
                    "hostname_is_cname",
                    format!(
                        "{name} is a CNAME in the zone {}; remove it first.",
                        zone.zone
                    ),
                ));
            }
        }
    }
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("networking.hostname_record_set", AuditOutcome::Success)
            .actor(who.account_id())
            .node(id)
            .metadata(serde_json::json!({
                "hostname": name,
                "zone": written.as_ref().map(|(z, _)| z),
                "changed": written.as_ref().is_some_and(|(_, c)| *c),
                "follow": req.follow,
            })),
    )
    .await
    .map_err(AppError::internal)?;
    tx.commit().await.map_err(AppError::internal)?;
    Ok(Json(HostnameRecordWritten {
        changed: written.is_some_and(|(_, c)| c),
        record: view(&state, id).await?,
    }))
}
