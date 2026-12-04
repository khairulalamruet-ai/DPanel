//! A server's own network settings (phase 20): its resolvers (T20.06).

use std::time::Duration;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::operations as ops_table;
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_node_protocol::{MAX_RESOLVERS, Operation, Output};
use builtpanel_operations::Request;
use builtpanel_rbac::{
    Principal, Require, RequireRecent,
    permissions::{NodesManage, NodesRead},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::NodesState;

/// How long a request waits for the node before it answers 202.
const WAIT: Duration = Duration::from_secs(8);

/// The node has not answered yet; the operation goes on.
#[derive(Debug, Serialize, ToSchema)]
pub struct NodePending {
    /// Follow it under `/api/v1/admin/operations/{id}`.
    pub operation_id: Uuid,
}

/// Sends an operation to the node and waits a little. `Err(id)`: not answered yet. A refusal of
/// the node's (`invalid_arguments`) becomes a 422 on `field`.
pub(crate) async fn ask(
    state: &NodesState,
    who: &Principal,
    node_id: Uuid,
    op: Operation,
    field: &'static str,
) -> Result<Result<Output, Uuid>, AppError> {
    let mut request = Request::new(node_id, op, format!("network:{}", Uuid::now_v7().simple()));
    request.created_by = Some(who.account_id());
    request.max_attempts = 1;
    let queued = state
        .operations
        .enqueue(&request)
        .await
        .map_err(crate::operations::map_error)?;
    let id = queued.operation().id;
    let started = std::time::Instant::now();
    loop {
        let row = ops_table::get(&state.db, id)
            .await
            .map_err(AppError::internal)?
            .ok_or_else(|| AppError::not_found("operation"))?;
        match row.status {
            ops_table::Status::Succeeded => {
                return row
                    .output
                    .and_then(|o| serde_json::from_value(o).ok())
                    .map(Ok)
                    .ok_or_else(|| AppError::internal(std::io::Error::other("unreadable answer")));
            }
            ops_table::Status::Failed => {
                let error = row.error.unwrap_or_default();
                let message = error["message"].as_str().unwrap_or_default();
                return Err(if error["code"] == "invalid_arguments" {
                    AppError::validation(vec![FieldError::new(
                        field,
                        "refused_by_node",
                        format!("The server refused it: {message}."),
                    )])
                } else {
                    AppError::unavailable(
                        "node_failed",
                        "The server could not do this; try again in a moment.",
                    )
                });
            }
            _ if started.elapsed() >= WAIT => return Ok(Err(id)),
            _ => tokio::time::sleep(Duration::from_millis(60)).await,
        }
    }
}

fn pending(operation_id: Uuid) -> Response {
    (StatusCode::ACCEPTED, Json(NodePending { operation_id })).into_response()
}

/// The resolvers a server uses.
#[derive(Debug, Serialize, ToSchema)]
pub struct ResolversView {
    /// In the order they are asked.
    pub servers: Vec<String>,
    /// How they are set on the server: `systemd-resolved` or `resolv.conf`.
    pub via: String,
}

fn resolvers_view(out: Output) -> Result<ResolversView, AppError> {
    match out {
        Output::Resolvers { servers, via } => Ok(ResolversView { servers, via }),
        _ => Err(AppError::internal(std::io::Error::other(
            "an answer of another kind",
        ))),
    }
}

/// The resolvers a server uses now, read on the server.
#[utoipa::path(
    get,
    path = "/api/v1/admin/nodes/{id}/resolvers",
    tag = "networking",
    operation_id = "adminGetResolvers",
    security(("session" = [])),
    params(("id" = Uuid, Path, description = "The node")),
    responses(
        (status = 200, description = "The resolvers", body = ResolversView),
        (status = 202, description = "The node has not answered yet", body = NodePending),
        (status = 403, description = "`permission_denied` (needs admin.nodes.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`node_revoked`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`node_failed`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn get_resolvers(
    State(state): State<NodesState>,
    who: Require<NodesRead>,
    Path(id): Path<Uuid>,
) -> Result<Response, AppError> {
    match ask(&state, &who.0, id, Operation::ReadResolvers, "servers").await? {
        Ok(out) => Ok(Json(resolvers_view(out)?).into_response()),
        Err(op) => Ok(pending(op)),
    }
}

/// New resolvers for a server.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetResolvers {
    /// One to three addresses, in the order they are asked.
    pub servers: Vec<String>,
}

/// Checks the addresses of a request.
pub(crate) fn resolver_list(servers: &[String]) -> Result<Vec<std::net::IpAddr>, FieldError> {
    let bad = |why: String| FieldError::new("servers", "invalid", why);
    if servers.is_empty() || servers.len() > MAX_RESOLVERS {
        return Err(bad(format!("Give 1 to {MAX_RESOLVERS} resolvers.")));
    }
    let mut out = Vec::with_capacity(servers.len());
    for s in servers {
        let s = s.trim();
        let ip: std::net::IpAddr = s
            .parse()
            .map_err(|_| bad(format!("{s}: not an IP address")))?;
        let ordinary = match ip {
            std::net::IpAddr::V4(v4) => {
                !(v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast())
            }
            std::net::IpAddr::V6(v6) => {
                !(v6.is_unspecified() || v6.is_multicast() || v6.to_ipv4_mapped().is_some())
            }
        };
        if !ordinary {
            return Err(bad(format!(
                "{s}: this kind of address cannot be a resolver"
            )));
        }
        if out.contains(&ip) {
            return Err(bad(format!("{s} is named twice")));
        }
        out.push(ip);
    }
    Ok(out)
}

/// Sets a server's resolvers. Each one is asked a question on the server first; when one does
/// not answer, nothing changes (422).
#[utoipa::path(
    put,
    path = "/api/v1/admin/nodes/{id}/resolvers",
    tag = "networking",
    operation_id = "adminSetResolvers",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The node"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = SetResolvers,
    responses(
        (status = 200, description = "The resolvers now", body = ResolversView),
        (status = 202, description = "The node has not answered yet", body = NodePending),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage), `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`node_revoked`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Not 1-3 usable addresses, or one did not answer (`refused_by_node`)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`node_failed`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn set_resolvers(
    State(state): State<NodesState>,
    RequireRecent(who, _): RequireRecent<NodesManage>,
    Path(id): Path<Uuid>,
    Json(req): Json<SetResolvers>,
) -> Result<Response, AppError> {
    let servers = resolver_list(&req.servers).map_err(|e| AppError::validation(vec![e]))?;
    let text: Vec<String> = servers.iter().map(ToString::to_string).collect();
    let answer = ask(
        &state,
        &who,
        id,
        Operation::SetResolvers { servers },
        "servers",
    )
    .await?;
    builtpanel_audit::insert(
        &state.db,
        &AuditEntry::new("networking.resolvers_set", Outcome::Success)
            .actor(who.account_id())
            .node(id)
            .metadata(serde_json::json!({ "servers": text, "answered": answer.is_ok() })),
    )
    .await
    .map_err(AppError::internal)?;
    match answer {
        Ok(out) => Ok(Json(resolvers_view(out)?).into_response()),
        Err(op) => Ok(pending(op)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn resolvers_are_one_to_three_distinct_addresses() {
        let v = |s: &[&str]| s.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            resolver_list(&v(&[" 1.1.1.1 ", "2606:4700:4700::1111"]))
                .unwrap()
                .len(),
            2
        );
        assert!(resolver_list(&v(&[])).is_err());
        assert!(resolver_list(&v(&["1.1.1.1", "1.0.0.1", "8.8.8.8", "9.9.9.9"])).is_err());
        assert!(resolver_list(&v(&["1.1.1.1", "1.1.1.1"])).is_err());
        assert!(resolver_list(&v(&["dns.google"])).is_err());
        assert!(resolver_list(&v(&["0.0.0.0"])).is_err());
        assert!(resolver_list(&v(&["224.0.0.1"])).is_err());
    }
}
