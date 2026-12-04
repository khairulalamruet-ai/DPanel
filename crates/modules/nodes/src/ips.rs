//! The IP list (phase 20): every address of every node, found on its interfaces or entered by an
//! administrator.

use std::time::Duration;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builtpanel_database::{node_ips, operations as ops_table};
use builtpanel_http_kit::{AppError, ProblemDetails};
use builtpanel_node_protocol::Operation;
use builtpanel_operations::Request;
use builtpanel_rbac::{
    Require,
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
