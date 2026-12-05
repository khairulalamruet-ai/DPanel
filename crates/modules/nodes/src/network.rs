//! A server's own network settings (phase 20): its resolvers (T20.06) and its host name (T20.07).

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

/// A host name to check or give a server.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HostnameRequest {
    /// A full host name (`server1.example.com`).
    pub name: String,
}

/// What a server's main address points back to.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReverseName {
    /// The address.
    pub address: String,
    /// Its PTR names (empty: none, or no answer).
    pub names: Vec<String>,
    /// One of them is the host name.
    pub matches: bool,
}

/// What the public DNS says about a host name for this server. Warnings do not stop a change.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostnameCheck {
    /// The name, lower-case.
    pub name: String,
    /// Its A and AAAA addresses.
    pub addresses: Vec<String>,
    /// One of them is an address of this server.
    pub points_here: bool,
    /// The PTR names of the server's main addresses.
    pub reverse: Vec<ReverseName>,
    /// Things to fix, in words.
    pub warnings: Vec<String>,
}

/// The server's new name and what followed it.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostnameChanged {
    /// The name now.
    pub name: String,
    /// The name before.
    pub previous: Option<String>,
    /// The mail server had the old name and takes the new one.
    pub mail_server_renamed: bool,
    /// Service certificates that move to the new name.
    pub certificates_renamed: u64,
    /// The check made before the change.
    pub check: HostnameCheck,
    /// With the host name record following (T21.04): the zone of the panel whose A/AAAA records
    /// for the new name were written.
    pub host_record_zone: Option<String>,
}

/// A lower-case full host name, or the reason it is not one.
pub(crate) fn hostname_of(text: &str) -> Result<String, FieldError> {
    let name = text.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = name.split('.').collect();
    let full = (1..=253).contains(&name.len())
        && labels.len() >= 2
        && labels.iter().all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && !labels
            .last()
            .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()));
    // The same rule as the node's (`netconf::valid_hostname` of the privileged helper).
    if full {
        Ok(name)
    } else {
        Err(FieldError::new(
            "name",
            "invalid",
            "Use a full host name such as server1.example.com.",
        ))
    }
}

/// How long the DNS questions of a check may take together.
pub(crate) const CHECK_WAIT: Duration = Duration::from_secs(6);

pub(crate) fn resolver() -> &'static builtpanel_dns::resolver::SystemResolver {
    static RESOLVER: std::sync::OnceLock<builtpanel_dns::resolver::SystemResolver> =
        std::sync::OnceLock::new();
    RESOLVER.get_or_init(builtpanel_dns::resolver::SystemResolver::new)
}

/// Turns what the DNS said into a check.
pub(crate) fn assess_hostname(
    name: &str,
    found: Option<Vec<std::net::IpAddr>>,
    server: &[std::net::IpAddr],
    reverse: Vec<(std::net::IpAddr, Option<Vec<String>>)>,
) -> HostnameCheck {
    let mut warnings = Vec::new();
    let addresses = found.clone().unwrap_or_default();
    let points_here = addresses.iter().any(|a| server.contains(a));
    match &found {
        None => warnings.push(format!(
            "The DNS did not answer for {name}; it could not be checked."
        )),
        Some(f) if f.is_empty() => warnings.push(format!(
            "{name} has no A or AAAA record: add one for this server's address."
        )),
        Some(_) if !points_here => warnings.push(format!(
            "{name} points to {}, not to this server.",
            addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Some(_) => {}
    }
    let reverse: Vec<ReverseName> = reverse
        .into_iter()
        .map(|(ip, names)| {
            let names = names.unwrap_or_default();
            let matches = names.iter().any(|n| n == name);
            if !matches {
                warnings.push(format!(
                    "The reverse DNS (PTR) of {ip} is not {name}: ask the provider of the address to set it, or mail may be refused."
                ));
            }
            ReverseName {
                address: ip.to_string(),
                names,
                matches,
            }
        })
        .collect();
    HostnameCheck {
        name: name.to_owned(),
        addresses: addresses.iter().map(ToString::to_string).collect(),
        points_here,
        reverse,
        warnings,
    }
}

/// Asks the public DNS about a host name for this server.
async fn check_hostname(
    state: &NodesState,
    node_id: Uuid,
    name: &str,
) -> Result<HostnameCheck, AppError> {
    let rows = builtpanel_database::node_ips::list(
        &state.db,
        &builtpanel_database::node_ips::Filter {
            node_id: Some(node_id),
            q: None,
        },
    )
    .await
    .map_err(AppError::internal)?;
    let server: Vec<std::net::IpAddr> =
        rows.iter().filter_map(|r| r.address.parse().ok()).collect();
    let mains: Vec<std::net::IpAddr> = rows
        .iter()
        .filter(|r| r.is_main)
        .filter_map(|r| r.address.parse().ok())
        .collect();
    let dns = resolver();
    let found = tokio::time::timeout(CHECK_WAIT, dns.addresses(name))
        .await
        .ok()
        .and_then(Result::ok);
    let mut reverse = Vec::new();
    for ip in mains {
        let names = tokio::time::timeout(CHECK_WAIT, dns.reverse(ip))
            .await
            .ok()
            .and_then(Result::ok);
        reverse.push((ip, names));
    }
    Ok(assess_hostname(name, found, &server, reverse))
}

pub(crate) async fn node_exists(state: &NodesState, id: Uuid) -> Result<(), AppError> {
    match builtpanel_database::nodes::status_of(&state.db, id)
        .await
        .map_err(AppError::internal)?
        .as_deref()
    {
        None | Some("revoked") => Err(AppError::not_found("node")),
        Some(_) => Ok(()),
    }
}

/// What the public DNS says about a host name for this server (A/AAAA and reverse DNS).
#[utoipa::path(
    post,
    path = "/api/v1/admin/nodes/{id}/hostname/check",
    tag = "networking",
    operation_id = "adminCheckHostname",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The node"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = HostnameRequest,
    responses(
        (status = 200, description = "The check", body = HostnameCheck),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Not a full host name", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn check_hostname_route(
    State(state): State<NodesState>,
    _who: Require<NodesManage>,
    Path(id): Path<Uuid>,
    Json(req): Json<HostnameRequest>,
) -> Result<Json<HostnameCheck>, AppError> {
    let name = hostname_of(&req.name).map_err(|e| AppError::validation(vec![e]))?;
    node_exists(&state, id).await?;
    Ok(Json(check_hostname(&state, id, &name).await?))
}

/// Gives a server a new host name. The mail server's name and the automatic and self-signed
/// service certificates for the old name follow. DNS problems are warnings, not refusals.
#[utoipa::path(
    put,
    path = "/api/v1/admin/nodes/{id}/hostname",
    tag = "networking",
    operation_id = "adminSetHostname",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The node"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = HostnameRequest,
    responses(
        (status = 200, description = "Done", body = HostnameChanged),
        (status = 202, description = "The node has not answered yet; the rest follows when it does", body = NodePending),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage), `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`node_revoked`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Not a full host name, or the node refused it", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`node_failed`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn set_hostname(
    State(state): State<NodesState>,
    RequireRecent(who, _): RequireRecent<NodesManage>,
    Path(id): Path<Uuid>,
    Json(req): Json<HostnameRequest>,
) -> Result<Response, AppError> {
    let name = hostname_of(&req.name).map_err(|e| AppError::validation(vec![e]))?;
    node_exists(&state, id).await?;
    let check = check_hostname(&state, id, &name).await?;
    let answer = ask(
        &state,
        &who,
        id,
        Operation::SetHostname { name: name.clone() },
        "name",
    )
    .await?;
    let audit = |renamed: Option<&builtpanel_database::nodes::Renamed>| {
        AuditEntry::new("networking.hostname_set", Outcome::Success)
            .actor(who.account_id())
            .node(id)
            .metadata(serde_json::json!({
                "name": name,
                "previous": renamed.and_then(|r| r.previous.clone()),
                "answered": renamed.is_some(),
                "warnings": check.warnings.len(),
            }))
    };
    match answer {
        Ok(Output::HostnameSet { name: set }) => {
            let mut tx = state.db.begin().await.map_err(AppError::internal)?;
            let renamed = builtpanel_database::nodes::rename_host(&mut tx, id, &set)
                .await
                .map_err(AppError::internal)?;
            builtpanel_audit::insert(&mut *tx, &audit(Some(&renamed)))
                .await
                .map_err(AppError::internal)?;
            tx.commit().await.map_err(AppError::internal)?;
            Ok(Json(HostnameChanged {
                name: set,
                previous: renamed.previous,
                mail_server_renamed: renamed.mail_server,
                certificates_renamed: renamed.certificates,
                host_record_zone: renamed.host_record,
                check,
            })
            .into_response())
        }
        Ok(_) => Err(AppError::internal(std::io::Error::other(
            "an answer of another kind",
        ))),
        Err(op) => {
            builtpanel_audit::insert(&state.db, &audit(None))
                .await
                .map_err(AppError::internal)?;
            Ok(pending(op))
        }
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

    #[test]
    fn host_names_are_checked_and_lower_cased() {
        assert_eq!(
            hostname_of(" Srv1.Example.COM. ").unwrap(),
            "srv1.example.com"
        );
        assert!(hostname_of("srv1").is_err());
        assert!(hostname_of("srv_1.example.com").is_err());
    }

    #[test]
    fn dns_problems_become_warnings() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        let server = [ip("203.0.113.7"), ip("2001:db8::7")];
        let good = assess_hostname(
            "srv.example.com",
            Some(vec![ip("203.0.113.7")]),
            &server,
            vec![(ip("203.0.113.7"), Some(vec!["srv.example.com".into()]))],
        );
        assert!(good.points_here && good.reverse[0].matches && good.warnings.is_empty());
        let elsewhere = assess_hostname(
            "srv.example.com",
            Some(vec![ip("198.51.100.1")]),
            &server,
            vec![(ip("203.0.113.7"), Some(vec!["vps-1.provider.net".into()]))],
        );
        assert!(!elsewhere.points_here);
        assert_eq!(elsewhere.warnings.len(), 2);
        assert!(elsewhere.warnings[0].contains("198.51.100.1"));
        let none = assess_hostname("srv.example.com", Some(vec![]), &server, vec![]);
        assert!(none.warnings[0].contains("no A or AAAA"));
        let silent = assess_hostname(
            "srv.example.com",
            None,
            &server,
            vec![(ip("203.0.113.7"), None)],
        );
        assert_eq!(silent.warnings.len(), 2);
    }
}
