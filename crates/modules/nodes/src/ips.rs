//! The IP list (phase 20): every address of every node, found on its interfaces or entered by an
//! administrator.

use std::time::Duration;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::{node_ips, operations as ops_table};
use builtpanel_http_kit::FieldError;
use builtpanel_http_kit::{AppError, ProblemDetails};
use builtpanel_node_protocol::Operation;
use builtpanel_operations::Request;
use builtpanel_rbac::{
    Require, RequireRecent,
    permissions::{NodesManage, NodesRead},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::NodesState;

/// How long a rescan waits for the node before it answers 202.
const RESCAN_WAIT: Duration = Duration::from_secs(8);

/// One address of a node.
#[derive(Debug, Serialize, ToSchema)]
pub struct IpView {
    /// The row.
    pub id: Uuid,
    /// The node.
    pub node_id: Uuid,
    /// The node's name.
    pub node_name: String,
    /// The address.
    #[schema(example = "203.0.113.7")]
    pub address: String,
    /// 4 or 6.
    pub family: u8,
    /// The length of its network prefix.
    pub prefix: u8,
    /// The interface it was found on.
    pub interface: Option<String>,
    /// `shared` (any number of accounts) or `dedicated` (one account).
    #[schema(example = "shared")]
    pub kind: String,
    /// The node's main address of its family: what domains get when nothing else is chosen.
    pub is_main: bool,
    /// Never handed out by itself.
    pub locked: bool,
    /// In use; a switched-off address is given to nothing.
    pub enabled: bool,
    /// The administrator's note.
    pub note: String,
    /// `detected` (on an interface) or `manual` (entered).
    pub origin: String,
    /// When the node last reported it (Unix seconds); none for one it never reported.
    pub last_seen_at: Option<i64>,
    /// When it was added (Unix seconds).
    pub created_at: i64,
    /// How many domains are served on it (the main address: also every domain of the node
    /// without an address of its own).
    pub domains: i64,
    /// How many accounts those domains belong to.
    pub accounts: i64,
    /// The node had it on an interface when it last reported.
    pub on_interface: bool,
}

impl From<node_ips::NodeIp> for IpView {
    fn from(r: node_ips::NodeIp) -> Self {
        Self {
            id: r.id,
            node_id: r.node_id,
            node_name: r.node_name,
            address: r.address,
            family: u8::try_from(r.family).unwrap_or(4),
            prefix: u8::try_from(r.prefix).unwrap_or(0),
            interface: r.interface,
            kind: r.kind,
            is_main: r.is_main,
            locked: r.locked,
            enabled: r.enabled,
            note: r.note,
            origin: r.origin,
            last_seen_at: r.last_seen_at,
            created_at: r.created_at,
            domains: r.domains,
            accounts: r.accounts,
            on_interface: r.on_interface,
        }
    }
}

/// The addresses.
#[derive(Debug, Serialize, ToSchema)]
pub struct IpList {
    /// By node, IPv4 first.
    pub items: Vec<IpView>,
}

/// Which addresses.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct IpQuery {
    /// Only this node's.
    pub node_id: Option<Uuid>,
    /// Only addresses that contain this text.
    pub q: Option<String>,
}

/// The addresses of every node (or one).
#[utoipa::path(
    get,
    path = "/api/v1/admin/ips",
    tag = "networking",
    operation_id = "adminListIps",
    security(("session" = [])),
    params(IpQuery),
    responses(
        (status = 200, description = "The addresses", body = IpList),
        (status = 403, description = "`permission_denied` (needs admin.nodes.read)", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list_ips(
    State(state): State<NodesState>,
    _who: Require<NodesRead>,
    Query(q): Query<IpQuery>,
) -> Result<Json<IpList>, AppError> {
    let rows = node_ips::list(
        &state.db,
        &node_ips::Filter {
            node_id: q.node_id,
            q: q.q
                .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect()),
        },
    )
    .await
    .map_err(AppError::internal)?;
    Ok(Json(IpList {
        items: rows.into_iter().map(IpView::from).collect(),
    }))
}

/// The node is slow: the scan goes on.
#[derive(Debug, Serialize, ToSchema)]
pub struct IpRescanPending {
    /// Follow it with GET /api/v1/admin/operations/{id}; the list has the result when it ends.
    pub operation_id: Uuid,
}

/// Reads the node's interfaces again and adds the addresses the list does not have yet.
#[utoipa::path(
    post,
    path = "/api/v1/admin/nodes/{id}/ips/rescan",
    tag = "networking",
    operation_id = "adminRescanIps",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The node"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 200, description = "The node's addresses after the scan", body = IpList),
        (status = 202, description = "The node has not answered yet", body = IpRescanPending),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`node_revoked`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`scan_failed`: the node could not list its interfaces", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn rescan_ips(
    State(state): State<NodesState>,
    who: Require<NodesManage>,
    Path(id): Path<Uuid>,
) -> Result<Response, AppError> {
    let mut request = Request::new(
        id,
        Operation::ReportAddresses,
        format!("addresses:rescan:{}", Uuid::now_v7()),
    );
    request.created_by = Some(who.0.account_id());
    request.max_attempts = 1;
    let queued = state
        .operations
        .enqueue(&request)
        .await
        .map_err(crate::operations::map_error)?;
    let op_id = queued.operation().id;
    let started = std::time::Instant::now();
    loop {
        let row = ops_table::get(&state.db, op_id)
            .await
            .map_err(AppError::internal)?
            .ok_or_else(|| AppError::not_found("operation"))?;
        match row.status {
            ops_table::Status::Succeeded => break,
            ops_table::Status::Failed => {
                return Err(AppError::unavailable(
                    "scan_failed",
                    "The node could not list its network interfaces.",
                ));
            }
            _ if started.elapsed() >= RESCAN_WAIT => {
                return Ok((
                    StatusCode::ACCEPTED,
                    Json(IpRescanPending {
                        operation_id: op_id,
                    }),
                )
                    .into_response());
            }
            _ => tokio::time::sleep(Duration::from_millis(60)).await,
        }
    }
    let rows = node_ips::list(
        &state.db,
        &node_ips::Filter {
            node_id: Some(id),
            q: None,
        },
    )
    .await
    .map_err(AppError::internal)?;
    Ok(Json(IpList {
        items: rows.into_iter().map(IpView::from).collect(),
    })
    .into_response())
}

/// Turns a refusal into the answer the client gets.
pub(crate) fn refused(r: node_ips::Refusal) -> AppError {
    use node_ips::Refusal;
    match r {
        Refusal::NotFound => AppError::not_found("ip"),
        Refusal::IsMain(a) => AppError::conflict(
            "ip_is_main",
            format!(
                "{a} is the main address of its server: make another one the main address first."
            ),
        ),
        Refusal::InUse { address, domains } => AppError::conflict(
            "ip_in_use",
            format!("Domains are served on {address}: {}.", domains.join(", ")),
        ),
        Refusal::SharedByAccounts(a) => AppError::conflict(
            "ip_shared_by_accounts",
            format!("More than one account uses {a}, so it cannot be dedicated to one."),
        ),
        Refusal::OnInterface(a) => AppError::conflict(
            "ip_on_interface",
            format!(
                "The server still has {a} on a network interface; switch it off instead, or take it off the server first."
            ),
        ),
        Refusal::NotUsable(a) => AppError::conflict(
            "ip_not_usable",
            format!("{a} must be on, shared and not locked to be the main address."),
        ),
        Refusal::BadPrefix => AppError::validation(vec![FieldError::new(
            "prefix",
            "out_of_range",
            "Use 1-32 for IPv4 and 1-128 for IPv6.",
        )]),
    }
}

/// Changes to an address; a field left out stays as it is.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateIp {
    /// The length of its network prefix.
    pub prefix: Option<u8>,
    /// `shared` or `dedicated`.
    pub kind: Option<String>,
    /// Never hand it out by itself.
    pub locked: Option<bool>,
    /// Switched off: given to nothing.
    pub enabled: Option<bool>,
    /// A note, up to 500 characters.
    pub note: Option<String>,
    /// `true`: make it the main address of its family on its server.
    #[serde(default)]
    pub main: bool,
}

/// Changes an address.
#[utoipa::path(
    patch,
    path = "/api/v1/admin/ips/{id}",
    tag = "networking",
    operation_id = "adminUpdateIp",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The address"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = UpdateIp,
    responses(
        (status = 200, description = "The address as it is now", body = IpView),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such address", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`ip_is_main`, `ip_in_use`, `ip_shared_by_accounts` or `ip_not_usable`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A field is not valid", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn update_ip(
    State(state): State<NodesState>,
    who: Require<NodesManage>,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateIp>,
) -> Result<Json<IpView>, AppError> {
    let mut errors = Vec::new();
    if let Some(k) = &req.kind
        && !["shared", "dedicated"].contains(&k.as_str())
    {
        errors.push(FieldError::new(
            "kind",
            "invalid",
            "Use shared or dedicated.",
        ));
    }
    if let Some(n) = &req.note
        && (n.chars().count() > 500 || n.chars().any(|c| c.is_control() && c != '\n'))
    {
        errors.push(FieldError::new(
            "note",
            "invalid",
            "Up to 500 characters, no control characters.",
        ));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    let changes = node_ips::Changes {
        prefix: req.prefix.map(i16::from),
        kind: req.kind.as_deref(),
        locked: req.locked,
        enabled: req.enabled,
        note: req.note.as_deref().map(str::trim),
        make_main: req.main,
    };
    let mut tx = state.db.begin().await.map_err(AppError::internal)?;
    let ip = node_ips::update(&mut tx, id, &changes)
        .await
        .map_err(AppError::internal)?
        .map_err(refused)?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("networking.ip_updated", Outcome::Success)
            .actor(who.0.account_id())
            .node(ip.node_id)
            .target("node_ip", ip.id)
            .metadata(serde_json::json!({
                "address": ip.address, "kind": ip.kind, "locked": ip.locked,
                "enabled": ip.enabled, "main": ip.is_main, "prefix": ip.prefix,
            })),
    )
    .await
    .map_err(AppError::internal)?;
    tx.commit().await.map_err(AppError::internal)?;
    Ok(Json(ip.into()))
}

/// Addresses to remove.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteIps {
    /// 1 to 256 addresses.
    pub ids: Vec<Uuid>,
}

/// What was removed.
#[derive(Debug, Serialize, ToSchema)]
pub struct DeletedIps {
    /// The addresses removed.
    pub addresses: Vec<String>,
}

/// Removes addresses from the list, all or none: not the main ones, not ones domains are served
/// on, and not ones the server still has on an interface (switch those off instead).
#[utoipa::path(
    delete,
    path = "/api/v1/admin/ips",
    tag = "networking",
    operation_id = "adminDeleteIps",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = DeleteIps,
    responses(
        (status = 200, description = "Removed", body = DeletedIps),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage), `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "One of them does not exist", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`ip_is_main`, `ip_in_use` or `ip_on_interface`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "No address, or too many", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn delete_ips(
    State(state): State<NodesState>,
    RequireRecent(who, _): RequireRecent<NodesManage>,
    Json(req): Json<DeleteIps>,
) -> Result<Json<DeletedIps>, AppError> {
    let mut ids = req.ids;
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() || ids.len() > 256 {
        return Err(AppError::validation(vec![FieldError::new(
            "ids",
            "out_of_range",
            "Give 1 to 256 addresses.",
        )]));
    }
    let mut tx = state.db.begin().await.map_err(AppError::internal)?;
    let gone = node_ips::delete_many(&mut tx, &ids)
        .await
        .map_err(AppError::internal)?
        .map_err(refused)?;
    for ip in &gone {
        builtpanel_audit::insert(
            &mut *tx,
            &AuditEntry::new("networking.ip_deleted", Outcome::Success)
                .actor(who.account_id())
                .node(ip.node_id)
                .target("node_ip", ip.id)
                .metadata(serde_json::json!({ "address": ip.address })),
        )
        .await
        .map_err(AppError::internal)?;
    }
    tx.commit().await.map_err(AppError::internal)?;
    Ok(Json(DeletedIps {
        addresses: gone.into_iter().map(|ip| ip.address).collect(),
    }))
}
