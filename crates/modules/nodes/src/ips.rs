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
    /// The panel puts it on its interface.
    pub configured: bool,
    /// Why the server could not put it there.
    pub config_error: Option<String>,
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
            configured: r.configured,
            config_error: r.config_error,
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
        Refusal::NoInterface(a) => AppError::validation(vec![FieldError::new(
            "configured",
            "no_interface",
            format!("The server has not reported which interface {a} is on."),
        )]),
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
    /// The panel puts it on its interface (`true`) or leaves the interface alone (`false`;
    /// one the panel put there is taken off).
    pub configured: Option<bool>,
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
        (status = 422, description = "A field is not valid (`configured`: the interface is not known)", body = ProblemDetails, content_type = "application/problem+json")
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
        configured: req.configured,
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

/// Most addresses one request adds.
pub const MAX_ADD: usize = 256;

/// IPv6 addresses made up inside a network.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GenerateIpv6 {
    /// The network, `2001:db8:1::/64` (a prefix of 1 to 124 bits).
    #[schema(example = "2001:db8:1::/64")]
    pub network: String,
    /// How many, 1 to 256.
    pub count: u16,
}

/// Addresses to add to a server's list.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddIps {
    /// Each one an address (`203.0.113.7`, `2001:db8::7`), an IPv4 range
    /// (`203.0.113.10-203.0.113.20`) or a network (`203.0.113.0/28`: its usable addresses).
    #[serde(default)]
    pub addresses: Vec<String>,
    /// Also made-up IPv6 addresses inside a network.
    pub generate_ipv6: Option<GenerateIpv6>,
    /// The prefix of the IPv4 addresses (default: the network's, else 32).
    pub prefix_v4: Option<u8>,
    /// The prefix of the IPv6 addresses (default: the network's, else 128).
    pub prefix_v6: Option<u8>,
    /// `shared` (default) or `dedicated`.
    pub kind: Option<String>,
    /// On (default) or switched off.
    pub enabled: Option<bool>,
    /// A note for all of them.
    pub note: Option<String>,
    /// The interface (default: the one the server's main address of the family is on).
    pub interface: Option<String>,
    /// The panel also puts them on the interface (default: only listed; the provider must route
    /// them to the server either way).
    #[serde(default)]
    pub configure: bool,
}

/// What adding did.
#[derive(Debug, Serialize, ToSchema)]
pub struct AddedIps {
    /// The addresses added.
    pub added: Vec<IpView>,
    /// Addresses the list had already (left as they were).
    pub skipped: Vec<String>,
}

/// An address that may be listed: no loopback, link-local, multicast, broadcast or unspecified
/// address.
pub(crate) fn usable(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            !(v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast())
        }
        std::net::IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6.to_ipv4_mapped().is_some())
        }
    }
}

/// Reads a network, `address/prefix`.
fn network(text: &str) -> Option<(std::net::IpAddr, u8)> {
    let (addr, len) = text.trim().split_once('/')?;
    let addr: std::net::IpAddr = addr.parse().ok()?;
    let len: u8 = len.parse().ok()?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    (len <= max).then_some((addr, len))
}

/// The addresses a request names, each with the prefix its entry implies (if any). `random`
/// gives the host part of made-up IPv6 addresses.
pub(crate) fn expand(
    entries: &[String],
    generate: Option<&GenerateIpv6>,
    mut random: impl FnMut() -> u128,
) -> Result<Vec<(std::net::IpAddr, Option<u8>)>, FieldError> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let bad =
        |what: &str, why: &str| FieldError::new("addresses", "invalid", format!("{what}: {why}"));
    let too_many = || {
        FieldError::new(
            "addresses",
            "too_many",
            format!("Add at most {MAX_ADD} addresses at a time."),
        )
    };
    let mut out: Vec<(IpAddr, Option<u8>)> = Vec::new();
    let push = |ip: IpAddr,
                prefix: Option<u8>,
                out: &mut Vec<(IpAddr, Option<u8>)>|
     -> Result<(), FieldError> {
        if !usable(&ip) {
            return Err(bad(&ip.to_string(), "this kind of address cannot be used"));
        }
        if !out.iter().any(|(a, _)| *a == ip) {
            if out.len() >= MAX_ADD {
                return Err(too_many());
            }
            out.push((ip, prefix));
        }
        Ok(())
    };
    for entry in entries {
        let e = entry.trim();
        if e.is_empty() {
            continue;
        }
        if e.len() > 100 {
            return Err(bad("an entry", "too long"));
        }
        if let Some((first, last)) = e.split_once('-') {
            let (Ok(a), Ok(b)) = (
                first.trim().parse::<Ipv4Addr>(),
                last.trim().parse::<Ipv4Addr>(),
            ) else {
                return Err(bad(e, "a range is two IPv4 addresses"));
            };
            let (a, b) = (u32::from(a), u32::from(b));
            if b < a || b - a >= MAX_ADD as u32 {
                return Err(bad(e, "the range is backwards or too long"));
            }
            for n in a..=b {
                push(IpAddr::V4(Ipv4Addr::from(n)), None, &mut out)?;
            }
        } else if e.contains('/') {
            let Some((addr, len)) = network(e) else {
                return Err(bad(e, "not a network"));
            };
            match addr {
                IpAddr::V4(v4) => {
                    if len < 24 {
                        return Err(bad(
                            e,
                            "use a network of at most 256 addresses (/24 or smaller)",
                        ));
                    }
                    let size = 1u32 << (32 - len);
                    let base = u32::from(v4) & !(size - 1);
                    for n in base..base + size {
                        // The network's own and its broadcast address are not usable hosts.
                        if size > 2 && (n == base || n == base + size - 1) {
                            continue;
                        }
                        push(IpAddr::V4(Ipv4Addr::from(n)), Some(len), &mut out)?;
                    }
                }
                IpAddr::V6(v6) => {
                    if len < 120 {
                        return Err(bad(e, "use generate_ipv6 for a large IPv6 network"));
                    }
                    let size = 1u128 << (128 - len);
                    let base = u128::from(v6) & !(size - 1);
                    for n in base..base + size {
                        if n == base {
                            continue;
                        }
                        push(IpAddr::V6(Ipv6Addr::from(n)), Some(len), &mut out)?;
                    }
                }
            }
        } else {
            let Ok(ip) = e.parse::<IpAddr>() else {
                return Err(bad(e, "not an address"));
            };
            push(ip, None, &mut out)?;
        }
    }
    if let Some(g) = generate {
        let gen_bad = |why: &str| FieldError::new("generate_ipv6", "invalid", why.to_owned());
        let Some((IpAddr::V6(v6), len)) = network(&g.network) else {
            return Err(gen_bad("Give an IPv6 network such as 2001:db8:1::/64."));
        };
        if !(1..=124).contains(&len) {
            return Err(gen_bad("The network needs a prefix of 1 to 124 bits."));
        }
        if g.count == 0 || usize::from(g.count) > MAX_ADD {
            return Err(gen_bad("Make 1 to 256 addresses."));
        }
        let host_mask = u128::MAX >> len;
        let base = u128::from(v6) & !host_mask;
        let mut made = 0;
        let mut tries = 0;
        while made < g.count && tries < 10_000 {
            tries += 1;
            let host = random() & host_mask;
            if host == 0 {
                continue;
            }
            let ip = IpAddr::V6(Ipv6Addr::from(base | host));
            let before = out.len();
            push(ip, Some(len), &mut out)?;
            if out.len() > before {
                made += 1;
            }
        }
    }
    if out.is_empty() {
        return Err(FieldError::new(
            "addresses",
            "required",
            "Give at least one address.",
        ));
    }
    Ok(out)
}

/// Adds addresses to a server's list, and with `configure` has the server put them on its
/// interface.
#[utoipa::path(
    post,
    path = "/api/v1/admin/nodes/{id}/ips",
    tag = "networking",
    operation_id = "adminAddIps",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The node"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = AddIps,
    responses(
        (status = 201, description = "Added", body = AddedIps),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage), `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "An address, prefix or interface is not valid", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn add_ips(
    State(state): State<NodesState>,
    RequireRecent(who, _): RequireRecent<NodesManage>,
    Path(id): Path<Uuid>,
    Json(req): Json<AddIps>,
) -> Result<(StatusCode, Json<AddedIps>), AppError> {
    match builtpanel_database::nodes::status_of(&state.db, id)
        .await
        .map_err(AppError::internal)?
        .as_deref()
    {
        None | Some("revoked") => return Err(AppError::not_found("node")),
        Some(_) => {}
    }
    if req.addresses.len() > MAX_ADD {
        return Err(AppError::validation(vec![FieldError::new(
            "addresses",
            "too_many",
            format!("Add at most {MAX_ADD} addresses at a time."),
        )]));
    }
    let mut errors = Vec::new();
    let kind = req.kind.clone().unwrap_or_else(|| "shared".to_owned());
    if !["shared", "dedicated"].contains(&kind.as_str()) {
        errors.push(FieldError::new(
            "kind",
            "invalid",
            "Use shared or dedicated.",
        ));
    }
    let note = req.note.as_deref().unwrap_or("").trim().to_owned();
    if note.chars().count() > 500 || note.chars().any(char::is_control) {
        errors.push(FieldError::new(
            "note",
            "invalid",
            "Up to 500 characters on one line.",
        ));
    }
    if req.prefix_v4.is_some_and(|p| !(1..=32).contains(&p)) {
        errors.push(FieldError::new("prefix_v4", "out_of_range", "Use 1-32."));
    }
    if req.prefix_v6.is_some_and(|p| !(1..=128).contains(&p)) {
        errors.push(FieldError::new("prefix_v6", "out_of_range", "Use 1-128."));
    }
    let wanted = match expand(&req.addresses, req.generate_ipv6.as_ref(), || {
        let mut b = [0u8; 16];
        let _ = getrandom::fill(&mut b);
        u128::from_be_bytes(b)
    }) {
        Ok(w) => w,
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    };
    let known = node_ips::interfaces(&state.db, id)
        .await
        .map_err(AppError::internal)?;
    if let Some(i) = &req.interface
        && !known.contains(i)
    {
        errors.push(FieldError::new(
            "interface",
            "unknown",
            "The server has not reported this interface.",
        ));
    }
    let mut interface_of = std::collections::HashMap::new();
    for family in [4, 6] {
        let i = match &req.interface {
            Some(i) => Some(i.clone()),
            None => node_ips::main_interface(&state.db, id, family)
                .await
                .map_err(AppError::internal)?,
        };
        interface_of.insert(family, i);
    }
    if req.configure
        && wanted
            .iter()
            .any(|(ip, _)| interface_of[&if ip.is_ipv4() { 4 } else { 6 }].is_none())
    {
        errors.push(FieldError::new(
            "interface",
            "required",
            "Name the interface to put the addresses on.",
        ));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    let items: Vec<node_ips::NewAddress<'_>> = wanted
        .iter()
        .map(|(ip, implied)| {
            let family = if ip.is_ipv4() { 4 } else { 6 };
            let prefix = if ip.is_ipv4() {
                req.prefix_v4.or(*implied).unwrap_or(32)
            } else {
                req.prefix_v6.or(*implied).unwrap_or(128)
            };
            node_ips::NewAddress {
                address: *ip,
                prefix: i16::from(prefix),
                interface: interface_of[&family].as_deref(),
                kind: &kind,
                enabled: req.enabled.unwrap_or(true),
                note: &note,
                configured: req.configure,
            }
        })
        .collect();
    let mut tx = state.db.begin().await.map_err(AppError::internal)?;
    let (added, skipped) = node_ips::add_manual(&mut tx, id, &items)
        .await
        .map_err(AppError::internal)?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("networking.ips_added", Outcome::Success)
            .actor(who.account_id())
            .node(id)
            .metadata(serde_json::json!({
                "added": added.len(), "skipped": skipped.len(), "configure": req.configure,
            })),
    )
    .await
    .map_err(AppError::internal)?;
    tx.commit().await.map_err(AppError::internal)?;
    let rows = node_ips::list(
        &state.db,
        &node_ips::Filter {
            node_id: Some(id),
            q: None,
        },
    )
    .await
    .map_err(AppError::internal)?;
    Ok((
        StatusCode::CREATED,
        Json(AddedIps {
            added: rows
                .into_iter()
                .filter(|r| added.contains(&r.id))
                .map(IpView::from)
                .collect(),
            skipped,
        }),
    ))
}

/// One domain and the addresses it is served on.
#[derive(Debug, Serialize, ToSchema)]
pub struct DomainIpView {
    /// The domain.
    pub domain_id: Uuid,
    /// Its name.
    pub fqdn: String,
    /// `primary`, `addon`, `sub` (follows its parent) or `alias`.
    pub kind: String,
    /// The account.
    pub tenant_id: Uuid,
    /// The account's name.
    pub username: String,
    /// The node.
    pub node_id: Uuid,
    /// The node's name.
    pub node_name: String,
    /// The IPv4 address chosen for it; none: the node's main one.
    pub ipv4_id: Option<Uuid>,
    /// The IPv4 address it is served on.
    pub ipv4: Option<String>,
    /// The IPv6 address chosen for it; none: the node's main one.
    pub ipv6_id: Option<Uuid>,
    /// The IPv6 address it is served on.
    pub ipv6: Option<String>,
}

impl From<builtpanel_database::domain_ips::DomainIps> for DomainIpView {
    fn from(r: builtpanel_database::domain_ips::DomainIps) -> Self {
        Self {
            domain_id: r.domain_id,
            fqdn: r.fqdn,
            kind: r.kind,
            tenant_id: r.tenant_id,
            username: r.username,
            node_id: r.node_id,
            node_name: r.node_name,
            ipv4_id: r.ipv4_id,
            ipv4: r.ipv4,
            ipv6_id: r.ipv6_id,
            ipv6: r.ipv6,
        }
    }
}

/// A page of domains.
#[derive(Debug, Serialize, ToSchema)]
pub struct DomainIpList {
    /// The domains on this page, by name.
    pub items: Vec<DomainIpView>,
    /// How many match in all.
    pub total: i64,
}

/// Which domains.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DomainIpQuery {
    /// Only this node's.
    pub node_id: Option<Uuid>,
    /// Only domains or accounts whose name contains this.
    pub q: Option<String>,
    /// Only domains served on this address.
    pub ip_id: Option<Uuid>,
    /// 1-500 (default 50).
    pub limit: Option<i64>,
    /// Default 0.
    pub offset: Option<i64>,
}

/// The domains and the addresses they are served on.
#[utoipa::path(
    get,
    path = "/api/v1/admin/domain-ips",
    tag = "networking",
    operation_id = "adminListDomainIps",
    security(("session" = [])),
    params(DomainIpQuery),
    responses(
        (status = 200, description = "The domains", body = DomainIpList),
        (status = 403, description = "`permission_denied` (needs admin.nodes.read)", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list_domain_ips(
    State(state): State<NodesState>,
    _who: Require<NodesRead>,
    Query(q): Query<DomainIpQuery>,
) -> Result<Json<DomainIpList>, AppError> {
    let (rows, total) = builtpanel_database::domain_ips::list(
        &state.db,
        &builtpanel_database::domain_ips::Filter {
            node_id: q.node_id,
            q: q.q
                .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect()),
            ip_id: q.ip_id,
            limit: q.limit.unwrap_or(50).clamp(1, 500),
            offset: q.offset.unwrap_or(0).clamp(0, 1_000_000),
        },
    )
    .await
    .map_err(AppError::internal)?;
    Ok(Json(DomainIpList {
        items: rows.into_iter().map(DomainIpView::from).collect(),
        total,
    }))
}

/// New addresses for domains, or for every domain of some accounts.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignIps {
    /// Domains with a zone of their own (main, addon, alias); their subdomains follow.
    #[serde(default)]
    pub domain_ids: Vec<Uuid>,
    /// Every such domain of these accounts.
    #[serde(default)]
    pub tenant_ids: Vec<Uuid>,
    /// `main` (the node's main address), an address id, or left out (unchanged).
    pub ipv4: Option<String>,
    /// The same for IPv6.
    pub ipv6: Option<String>,
}

/// One domain whose address changed.
#[derive(Debug, Serialize, ToSchema)]
pub struct DomainIpChange {
    /// The domain.
    pub domain_id: Uuid,
    /// Its name.
    pub fqdn: String,
    /// The IPv4 address before.
    pub ipv4_before: Option<String>,
    /// The IPv4 address now.
    pub ipv4_after: Option<String>,
    /// The IPv6 address before.
    pub ipv6_before: Option<String>,
    /// The IPv6 address now.
    pub ipv6_after: Option<String>,
}

/// What assigning did.
#[derive(Debug, Serialize, ToSchema)]
pub struct AssignedIps {
    /// The domains whose address changed (their zones are pushed again).
    pub changed: Vec<DomainIpChange>,
}

/// Serves domains on other addresses: their zones' A and AAAA records that held the old address
/// get the new one. All or none.
#[utoipa::path(
    put,
    path = "/api/v1/admin/domain-ips",
    tag = "networking",
    operation_id = "adminAssignIps",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = AssignIps,
    responses(
        (status = 200, description = "Done", body = AssignedIps),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "A domain does not exist", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`ip_disabled` or `ip_dedicated` (it would serve a second account)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Nothing chosen, too many domains, a subdomain (choose its parent), or an address of another node or family", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn assign_ips(
    State(state): State<NodesState>,
    who: Require<NodesManage>,
    Json(req): Json<AssignIps>,
) -> Result<Json<AssignedIps>, AppError> {
    use builtpanel_database::domain_ips::{AssignRefusal, Choice};
    let choice = |field: &'static str, v: &Option<String>| -> Result<Choice, AppError> {
        match v.as_deref() {
            None => Ok(Choice::Keep),
            Some("main") => Ok(Choice::Main),
            Some(id) => id.parse().map(Choice::Ip).map_err(|_| {
                AppError::validation(vec![FieldError::new(
                    field,
                    "invalid",
                    "Use main or an address id.",
                )])
            }),
        }
    };
    let (ipv4, ipv6) = (choice("ipv4", &req.ipv4)?, choice("ipv6", &req.ipv6)?);
    if ipv4 == Choice::Keep && ipv6 == Choice::Keep {
        return Err(AppError::validation(vec![FieldError::new(
            "ipv4",
            "required",
            "Choose an IPv4 or IPv6 address.",
        )]));
    }
    if req.domain_ids.len() + req.tenant_ids.len() > 500 {
        return Err(AppError::validation(vec![FieldError::new(
            "domain_ids",
            "too_many",
            "Up to 500 at a time.",
        )]));
    }
    let mut ids = req.domain_ids.clone();
    if !req.tenant_ids.is_empty() {
        let more: Vec<Uuid> = builtpanel_database::sqlx::query_scalar(
            "SELECT id FROM domains WHERE tenant_id = ANY($1) AND kind <> 'sub' ORDER BY fqdn",
        )
        .bind(&req.tenant_ids)
        .fetch_all(&state.db)
        .await
        .map_err(AppError::internal)?;
        ids.extend(more);
    }
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Err(AppError::validation(vec![FieldError::new(
            "domain_ids",
            "required",
            "Choose at least one domain.",
        )]));
    }
    let mut tx = state.db.begin().await.map_err(AppError::internal)?;
    let changed = match builtpanel_database::domain_ips::assign(&mut tx, &ids, ipv4, ipv6)
        .await
        .map_err(AppError::internal)?
    {
        Ok(c) => c,
        Err(AssignRefusal::NoDomain(_)) => return Err(AppError::not_found("domain")),
        Err(AssignRefusal::Subdomain(d)) => {
            return Err(AppError::validation(vec![FieldError::new(
                "domain_ids",
                "subdomain",
                format!("{d} follows its parent domain: choose the parent."),
            )]));
        }
        Err(AssignRefusal::WrongIp(_)) => {
            return Err(AppError::validation(vec![FieldError::new(
                "ipv4",
                "wrong_ip",
                "The address is not one of this server's, or of the other family.",
            )]));
        }
        Err(AssignRefusal::Disabled(a)) => {
            return Err(AppError::conflict(
                "ip_disabled",
                format!("{a} is switched off."),
            ));
        }
        Err(AssignRefusal::Dedicated(a)) => {
            return Err(AppError::conflict(
                "ip_dedicated",
                format!("{a} is dedicated to one account."),
            ));
        }
    };
    let text = |a: Option<std::net::IpAddr>| a.map(|a| a.to_string());
    for c in &changed {
        builtpanel_audit::insert(
            &mut *tx,
            &AuditEntry::new("networking.domain_ip_changed", Outcome::Success)
                .actor(who.0.account_id())
                .target("domain", c.domain_id)
                .metadata(serde_json::json!({
                    "fqdn": c.fqdn,
                    "ipv4": [text(c.ipv4.0), text(c.ipv4.1)],
                    "ipv6": [text(c.ipv6.0), text(c.ipv6.1)],
                })),
        )
        .await
        .map_err(AppError::internal)?;
    }
    tx.commit().await.map_err(AppError::internal)?;
    Ok(Json(AssignedIps {
        changed: changed
            .into_iter()
            .map(|c| DomainIpChange {
                domain_id: c.domain_id,
                fqdn: c.fqdn,
                ipv4_before: text(c.ipv4.0),
                ipv4_after: text(c.ipv4.1),
                ipv6_before: text(c.ipv6.0),
                ipv6_after: text(c.ipv6.1),
            })
            .collect(),
    }))
}

/// One old address (or network) and its new one.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MigratePair {
    /// An address, or a network such as `203.0.113.0/29`.
    pub from: String,
    /// The new address, or a network of the same size.
    pub to: String,
}

/// Moving a server's addresses to new ones.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MigrateIps {
    /// The server.
    pub node_id: Uuid,
    /// The old and new addresses.
    pub pairs: Vec<MigratePair>,
}

/// What moving one address does.
#[derive(Debug, Serialize, ToSchema)]
pub struct PlannedMove {
    /// The address now.
    pub from: String,
    /// The address after.
    pub to: String,
    /// It is the server's main address of its family.
    pub is_main: bool,
    /// The server has reported the new address on an interface. When not, the move still goes
    /// ahead (the provider may switch later), but sites on it stop answering until it does.
    pub to_on_server: bool,
    /// The new address was in the list already; that entry is merged into this one.
    pub to_listed: bool,
    /// Domains served on it.
    pub domains: i64,
    /// Their accounts (at most 50 names).
    pub accounts: Vec<String>,
    /// A and AAAA records that change.
    pub records: i64,
    /// TXT (SPF) records that change.
    pub spf_records: i64,
}

/// What a migration does (preview) or did.
#[derive(Debug, Serialize, ToSchema)]
pub struct IpMigration {
    /// It was carried out (false for a preview).
    pub applied: bool,
    /// One entry per address.
    pub moves: Vec<PlannedMove>,
    /// DNS zones that change (they are pushed again).
    pub zones: usize,
}

/// The address moves a request names. Entries from a network are marked: only those the server
/// lists are moved.
pub(crate) fn pairs_to_moves(
    pairs: &[MigratePair],
) -> Result<Vec<(builtpanel_database::ip_migration::Move, bool)>, FieldError> {
    use builtpanel_database::ip_migration::{MAX_MOVES, Move};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let bad = |what: &str, why: &str| FieldError::new("pairs", "invalid", format!("{what}: {why}"));
    let too_many = || {
        FieldError::new(
            "pairs",
            "too_many",
            format!("Move at most {MAX_MOVES} addresses at a time."),
        )
    };
    let mut out = Vec::new();
    for p in pairs {
        let (from, to) = (p.from.trim(), p.to.trim());
        if from.len() > 100 || to.len() > 100 {
            return Err(bad("an entry", "too long"));
        }
        let what = format!("{from} -> {to}");
        if from.contains('/') || to.contains('/') {
            let (Some((a, la)), Some((b, lb))) = (network(from), network(to)) else {
                return Err(bad(&what, "give two networks"));
            };
            if a.is_ipv4() != b.is_ipv4() || la != lb {
                return Err(bad(
                    &what,
                    "the networks must be of one family and one size",
                ));
            }
            match (a, b) {
                (IpAddr::V4(a), IpAddr::V4(b)) => {
                    if la < 24 {
                        return Err(bad(&what, "use a network of at most 256 addresses"));
                    }
                    let size = 1u32 << (32 - la);
                    let (ba, bb) = (u32::from(a) & !(size - 1), u32::from(b) & !(size - 1));
                    for n in 0..size {
                        if out.len() >= MAX_MOVES {
                            return Err(too_many());
                        }
                        out.push((
                            Move {
                                from: IpAddr::V4(Ipv4Addr::from(ba + n)),
                                to: IpAddr::V4(Ipv4Addr::from(bb + n)),
                            },
                            true,
                        ));
                    }
                }
                (IpAddr::V6(a), IpAddr::V6(b)) => {
                    if la < 120 {
                        return Err(bad(&what, "use a network of at most 256 addresses"));
                    }
                    let size = 1u128 << (128 - la);
                    let (ba, bb) = (u128::from(a) & !(size - 1), u128::from(b) & !(size - 1));
                    for n in 0..size {
                        if out.len() >= MAX_MOVES {
                            return Err(too_many());
                        }
                        out.push((
                            Move {
                                from: IpAddr::V6(Ipv6Addr::from(ba + n)),
                                to: IpAddr::V6(Ipv6Addr::from(bb + n)),
                            },
                            true,
                        ));
                    }
                }
                _ => return Err(bad(&what, "the networks must be of one family")),
            }
        } else {
            let (Ok(a), Ok(b)) = (from.parse::<IpAddr>(), to.parse::<IpAddr>()) else {
                return Err(bad(&what, "give two addresses"));
            };
            if a.is_ipv4() != b.is_ipv4() {
                return Err(bad(&what, "both addresses must be of one family"));
            }
            if out.len() >= MAX_MOVES {
                return Err(too_many());
            }
            out.push((Move { from: a, to: b }, false));
        }
    }
    if let Some((m, _)) = out.iter().find(|(m, _)| !usable(&m.to)) {
        return Err(bad(
            &m.to.to_string(),
            "this kind of address cannot be used",
        ));
    }
    if out.is_empty() {
        return Err(FieldError::new(
            "pairs",
            "required",
            "Give at least one address to move.",
        ));
    }
    Ok(out)
}

/// Shared by the preview and the migration: runs it in a transaction, which is kept only when
/// `commit` is set.
async fn migrate(
    state: &NodesState,
    who: &builtpanel_rbac::Principal,
    req: &MigrateIps,
    commit: bool,
) -> Result<IpMigration, AppError> {
    use builtpanel_database::ip_migration::{self, Refusal};
    match builtpanel_database::nodes::status_of(&state.db, req.node_id)
        .await
        .map_err(AppError::internal)?
        .as_deref()
    {
        None | Some("revoked") => return Err(AppError::not_found("node")),
        Some(_) => {}
    }
    if req.pairs.len() > ip_migration::MAX_MOVES {
        return Err(AppError::validation(vec![FieldError::new(
            "pairs",
            "too_many",
            format!(
                "Move at most {} addresses at a time.",
                ip_migration::MAX_MOVES
            ),
        )]));
    }
    let named = pairs_to_moves(&req.pairs).map_err(|e| AppError::validation(vec![e]))?;
    let listed: std::collections::HashSet<std::net::IpAddr> = node_ips::list(
        &state.db,
        &node_ips::Filter {
            node_id: Some(req.node_id),
            q: None,
        },
    )
    .await
    .map_err(AppError::internal)?
    .into_iter()
    .filter_map(|r| r.address.parse().ok())
    .collect();
    let moves: Vec<ip_migration::Move> = named
        .into_iter()
        .filter(|(m, from_network)| !from_network || listed.contains(&m.from))
        .map(|(m, _)| m)
        .collect();
    if moves.is_empty() {
        return Err(AppError::validation(vec![FieldError::new(
            "pairs",
            "unknown_from",
            "The server lists none of these addresses.",
        )]));
    }
    let mut tx = state.db.begin().await.map_err(AppError::internal)?;
    let (planned, zones) = match ip_migration::apply(&mut tx, req.node_id, &moves)
        .await
        .map_err(AppError::internal)?
    {
        Ok(done) => done,
        Err(Refusal::UnknownFrom(a)) => {
            return Err(AppError::validation(vec![FieldError::new(
                "pairs",
                "unknown_from",
                format!("{a} is not in this server's IP list."),
            )]));
        }
        Err(Refusal::MixedFamilies(a)) => {
            return Err(AppError::validation(vec![FieldError::new(
                "pairs",
                "invalid",
                format!("{a}: both addresses must be of one family."),
            )]));
        }
        Err(Refusal::Repeated(a)) => {
            return Err(AppError::validation(vec![FieldError::new(
                "pairs",
                "repeated",
                format!("{a} is named twice, or two addresses move to one."),
            )]));
        }
        Err(Refusal::ToInUse(a)) => {
            return Err(AppError::conflict(
                "ip_in_use",
                format!("{a} is listed already as a main address or serves domains."),
            ));
        }
    };
    if commit {
        builtpanel_audit::insert(
            &mut *tx,
            &AuditEntry::new("networking.ips_migrated", Outcome::Success)
                .actor(who.account_id())
                .node(req.node_id)
                .metadata(serde_json::json!({
                    "map": planned
                        .iter()
                        .map(|p| [p.from.to_string(), p.to.to_string()])
                        .collect::<Vec<_>>(),
                    "zones": zones.len(),
                })),
        )
        .await
        .map_err(AppError::internal)?;
        tx.commit().await.map_err(AppError::internal)?;
    } else {
        tx.rollback().await.map_err(AppError::internal)?;
    }
    Ok(IpMigration {
        applied: commit,
        moves: planned
            .into_iter()
            .map(|p| PlannedMove {
                from: p.from.to_string(),
                to: p.to.to_string(),
                is_main: p.is_main,
                to_on_server: p.to_on_server,
                to_listed: p.to_listed,
                domains: p.domains,
                accounts: p.accounts,
                records: p.records,
                spf_records: p.spf_records,
            })
            .collect(),
        zones: zones.len(),
    })
}

/// What moving addresses would change: domains, accounts and records. Nothing is changed.
#[utoipa::path(
    post,
    path = "/api/v1/admin/ips/migrate/preview",
    tag = "networking",
    operation_id = "adminPreviewIpMigration",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = MigrateIps,
    responses(
        (status = 200, description = "What would change", body = IpMigration),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`ip_in_use`: a new address is a main address or serves domains already", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A pair is not valid, names an unlisted address, or repeats one", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn preview_ip_migration(
    State(state): State<NodesState>,
    who: Require<NodesManage>,
    Json(req): Json<MigrateIps>,
) -> Result<Json<IpMigration>, AppError> {
    migrate(&state, &who.0, &req, false).await.map(Json)
}

/// Moves a server to new addresses: its IP list, its own address, and every A, AAAA and SPF value
/// of its domains' zones. All in one transaction; the audit log keeps the whole map.
#[utoipa::path(
    post,
    path = "/api/v1/admin/ips/migrate",
    tag = "networking",
    operation_id = "adminMigrateIps",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = MigrateIps,
    responses(
        (status = 200, description = "Done", body = IpMigration),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage), `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`ip_in_use`: a new address is a main address or serves domains already", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A pair is not valid, names an unlisted address, or repeats one", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn migrate_ips(
    State(state): State<NodesState>,
    RequireRecent(who, _): RequireRecent<NodesManage>,
    Json(req): Json<MigrateIps>,
) -> Result<Json<IpMigration>, AppError> {
    migrate(&state, &who, &req, true).await.map(Json)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn texts(v: &[(std::net::IpAddr, Option<u8>)]) -> Vec<String> {
        v.iter()
            .map(|(a, p)| format!("{a}{}", p.map(|p| format!("/{p}")).unwrap_or_default()))
            .collect()
    }

    #[test]
    fn entries_become_addresses() {
        let e = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let got = expand(
            &e(&["203.0.113.7", " 2001:db8::7 ", "203.0.113.7"]),
            None,
            || 0,
        )
        .unwrap();
        assert_eq!(texts(&got), ["203.0.113.7", "2001:db8::7"]);
        let got = expand(&e(&["203.0.113.10-203.0.113.12"]), None, || 0).unwrap();
        assert_eq!(
            texts(&got),
            ["203.0.113.10", "203.0.113.11", "203.0.113.12"]
        );
        let got = expand(&e(&["203.0.113.0/30"]), None, || 0).unwrap();
        assert_eq!(
            texts(&got),
            ["203.0.113.1/30", "203.0.113.2/30"],
            "no network or broadcast"
        );
        let got = expand(&e(&["203.0.113.9/32"]), None, || 0).unwrap();
        assert_eq!(texts(&got), ["203.0.113.9/32"]);
        assert_eq!(
            expand(&e(&["203.0.113.0/24"]), None, || 0).unwrap().len(),
            254
        );
        let got = expand(&e(&["2001:db8::/126"]), None, || 0).unwrap();
        assert_eq!(
            texts(&got),
            ["2001:db8::1/126", "2001:db8::2/126", "2001:db8::3/126"]
        );
    }

    #[test]
    fn bad_and_oversized_entries_are_refused() {
        let e = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        for bad in [
            &["127.0.0.1"][..],
            &["fe80::1"],
            &["224.0.0.1"],
            &["x"],
            &["203.0.113.0/16"],
            &["2001:db8::/64"],
            &["203.0.113.9-203.0.113.1"],
            &["203.0.110.0-203.0.113.255"],
            &["203.0.113.0/33"],
            &[""],
        ] {
            assert!(expand(&e(bad), None, || 0).is_err(), "{bad:?}");
        }
        let many: Vec<String> = (0..2).map(|i| format!("198.51.{i}.0/24")).collect();
        assert_eq!(expand(&many, None, || 0).unwrap_err().code, "too_many");
    }

    #[test]
    fn made_up_ipv6_addresses_stay_in_their_network() {
        let mut n = 0u128;
        let got = expand(
            &[],
            Some(&GenerateIpv6 {
                network: "2001:db8:1:2::/64".into(),
                count: 3,
            }),
            || {
                n += 0x1_0000_0000_0000_0001;
                n | (u128::MAX << 64)
            },
        )
        .unwrap();
        assert_eq!(got.len(), 3);
        for (ip, prefix) in &got {
            assert!(ip.to_string().starts_with("2001:db8:1:2:"), "{ip}");
            assert_eq!(*prefix, Some(64));
        }
        assert!(
            expand(
                &[],
                Some(&GenerateIpv6 {
                    network: "203.0.113.0/24".into(),
                    count: 3
                }),
                || 1
            )
            .is_err()
        );
        assert!(
            expand(
                &[],
                Some(&GenerateIpv6 {
                    network: "2001:db8::/64".into(),
                    count: 0
                }),
                || 1
            )
            .is_err()
        );
    }

    #[test]
    fn pairs_become_moves() {
        let p = |from: &str, to: &str| MigratePair {
            from: from.into(),
            to: to.into(),
        };
        let got = pairs_to_moves(&[p("203.0.113.7", "198.51.100.7")]).unwrap();
        assert_eq!(got.len(), 1);
        assert!(!got[0].1);
        assert_eq!(got[0].0.to.to_string(), "198.51.100.7");
        let got = pairs_to_moves(&[p("203.0.113.0/30", "198.51.100.4/30")]).unwrap();
        let texts: Vec<String> = got
            .iter()
            .map(|(m, _)| format!("{}>{}", m.from, m.to))
            .collect();
        assert_eq!(
            texts,
            [
                "203.0.113.0>198.51.100.4",
                "203.0.113.1>198.51.100.5",
                "203.0.113.2>198.51.100.6",
                "203.0.113.3>198.51.100.7"
            ]
        );
        assert!(got.iter().all(|(_, n)| *n));
        let got = pairs_to_moves(&[p("2001:db8::/126", "2001:db8:1::/126")]).unwrap();
        assert_eq!(got.len(), 4);
        assert!(pairs_to_moves(&[p("203.0.113.0/29", "198.51.100.0/30")]).is_err());
        assert!(pairs_to_moves(&[p("203.0.113.0/23", "198.51.100.0/23")]).is_err());
        assert!(pairs_to_moves(&[p("203.0.113.7", "2001:db8::1")]).is_err());
        assert!(pairs_to_moves(&[p("203.0.113.7", "127.0.0.1")]).is_err());
        assert!(pairs_to_moves(&[p("203.0.113.7", "nope")]).is_err());
        assert!(pairs_to_moves(&[]).is_err());
    }
}
