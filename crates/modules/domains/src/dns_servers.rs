//! The servers of the DNS cluster (T21.06).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/dns/servers` | `admin.domains.read` |
//! | POST | `/api/v1/admin/dns/servers` | `admin.domains.manage`, sudo mode |
//! | PATCH | `/api/v1/admin/dns/servers/{id}` | `admin.domains.manage`, sudo mode |
//! | DELETE | `/api/v1/admin/dns/servers/{id}` | `admin.domains.manage`, sudo mode |
//! | POST | `/api/v1/admin/dns/servers/{id}/test` | `admin.domains.manage` |
//! | PUT | `/api/v1/admin/dns/cluster` | `admin.domains.manage`, sudo mode |
//!
//! A server is a PowerDNS Authoritative server the panel reaches through its HTTP API, with an
//! API key that is kept sealed and never shown again. It is added only when it answers with that
//! key (its version is read); otherwise 422 says why. With the cluster on, every zone is pushed
//! to every enabled server (see `builtpanel_dns::cluster`); the role (`primary`, `secondary`) is
//! only shown. A server is turned off after `failure_limit` failures in a row (10 unless set; 0:
//! never) and the administrators are told; turning it on again pushes what it missed. Deleting
//! a server leaves its zones on it.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post, put},
};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::dns_servers::{self as store, Server, WriteError};
use builtpanel_dns::cluster::{open_key, probe};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{
    Require, RequireRecent,
    permissions::{DomainsManage, DomainsRead},
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{DomainsState, internal};

/// Failures in a row that turn a server off unless set otherwise.
const DEFAULT_FAILURE_LIMIT: u32 = 10;

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new()
        .route("/api/v1/admin/dns/servers", get(list).post(add))
        .route(
            "/api/v1/admin/dns/servers/{id}",
            axum::routing::patch(update).delete(remove),
        )
        .route("/api/v1/admin/dns/servers/{id}/test", post(test))
        .route("/api/v1/admin/dns/cluster", put(set_cluster))
}

/// A DNS server of the cluster. Its API key is never shown.
#[derive(Debug, Serialize, ToSchema)]
pub struct DnsServerView {
    /// Id.
    pub id: Uuid,
    /// Its name in the panel.
    #[schema(example = "ns2 Frankfurt")]
    pub name: String,
    /// The name server's own name, shown only.
    #[schema(example = "ns2.example.net")]
    pub hostname: Option<String>,
    /// Where its PowerDNS API is.
    #[schema(example = "http://192.0.2.10:8081")]
    pub api_url: String,
    /// PowerDNS's server id.
    #[schema(example = "localhost")]
    pub server_id: String,
    /// `primary` or `secondary`, shown only: every server gets every zone the same way.
    pub role: String,
    /// Whether zones are pushed to it.
    pub enabled: bool,
    /// Why it is off: `admin` or `failures`.
    pub disabled_reason: Option<String>,
    /// `online`, `offline` (the last check or push failed), `disabled` or `unknown` (not checked
    /// yet).
    pub status: String,
    /// Its software and version, from the last check.
    pub version: Option<String>,
    /// How long the last check took, in milliseconds.
    pub latency_ms: Option<i32>,
    /// The last failure.
    pub last_error: Option<String>,
    /// Failures in a row now.
    pub failures: i32,
    /// Failures in a row that turn it off; 0: never.
    pub failure_limit: u32,
    /// When it was last checked (Unix seconds).
    pub checked_at: Option<i64>,
    /// When a zone was last pushed to it (Unix seconds).
    pub last_sync_at: Option<i64>,
    /// Zones it has the latest of.
    pub zones_synced: i64,
    /// Zones it does not have the latest of yet.
    pub zones_behind: i64,
    /// Zones it refused (tried again after a while).
    pub zones_failed: i64,
    /// When it was added (Unix seconds).
    pub created_at: i64,
}

impl From<Server> for DnsServerView {
    fn from(s: Server) -> Self {
        let status = if !s.enabled {
            "disabled"
        } else {
            match s.healthy {
                Some(true) => "online",
                Some(false) => "offline",
                None => "unknown",
            }
        };
        Self {
            id: s.id,
            name: s.name,
            hostname: s.hostname,
            api_url: s.api_url,
            server_id: s.server_id,
            role: s.role,
            enabled: s.enabled,
            disabled_reason: s.disabled_reason,
            status: status.to_owned(),
            version: s.version,
            latency_ms: s.latency_ms,
            last_error: s.last_error,
            failures: s.failures,
            failure_limit: s
                .failure_limit
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0),
            checked_at: s.checked_at,
            last_sync_at: s.last_sync_at,
            zones_synced: s.zones_synced,
            zones_behind: s.zones_behind,
            zones_failed: s.zones_failed,
            created_at: s.created_at,
        }
    }
}

/// The cluster as a whole.
#[derive(Debug, Serialize, ToSchema)]
pub struct ClusterOverview {
    /// Whether zones go to the cluster's servers (off: only to the DNS server of the settings).
    pub enabled: bool,
    /// Servers.
    pub total_servers: usize,
    /// Servers that are on.
    pub enabled_servers: usize,
    /// Servers that are on and answered the last check.
    pub online_servers: usize,
    /// Zones of the panel.
    pub total_zones: i64,
}

/// Every server and the cluster.
#[derive(Debug, Serialize, ToSchema)]
pub struct DnsServerList {
    /// By name.
    pub items: Vec<DnsServerView>,
    /// The cluster.
    pub overview: ClusterOverview,
}

/// A server to add. The API key is kept sealed and never shown again.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddDnsServer {
    /// Its name in the panel (1 to 100 characters).
    pub name: String,
    /// The name server's own name, shown only.
    pub hostname: Option<String>,
    /// Where its PowerDNS API is: `http(s)://host[:port]`, no path.
    #[schema(example = "http://192.0.2.10:8081")]
    pub api_url: String,
    /// The API key (`api-key` of its configuration).
    pub api_key: String,
    /// PowerDNS's server id (default `localhost`).
    pub server_id: Option<String>,
    /// `primary` or `secondary` (default).
    pub role: Option<String>,
    /// Whether zones are pushed to it (default true).
    pub enabled: Option<bool>,
    /// Failures in a row that turn it off (default 10; 0: never; at most 10000).
    pub failure_limit: Option<u32>,
}

/// What to change of a server; what is left out stays.
#[derive(Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateDnsServer {
    /// Its name in the panel.
    pub name: Option<String>,
    /// The name server's own name; an empty text clears it.
    pub hostname: Option<String>,
    /// Where its PowerDNS API is.
    pub api_url: Option<String>,
    /// A new API key.
    pub api_key: Option<String>,
    /// PowerDNS's server id.
    pub server_id: Option<String>,
    /// `primary` or `secondary`.
    pub role: Option<String>,
    /// On or off; turning it on clears its failures and pushes what it missed.
    pub enabled: Option<bool>,
    /// Failures in a row that turn it off (0: never).
    pub failure_limit: Option<u32>,
}

/// What a connection test found.
#[derive(Debug, Serialize, ToSchema)]
pub struct DnsServerTest {
    /// It answered with its key.
    pub ok: bool,
    /// Its software and version.
    pub version: Option<String>,
    /// How long it took, in milliseconds.
    pub latency_ms: Option<i32>,
    /// Why not.
    pub error: Option<String>,
}

/// A deleted server.
#[derive(Debug, Serialize, ToSchema)]
pub struct DnsServerDeleted {
    /// Its name. Its zones stay on it.
    pub name: String,
}

/// Turn the cluster on or off.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetCluster {
    /// On: every zone goes to every enabled server as well.
    pub enabled: bool,
}

fn field(name: &'static str, code: &'static str, message: impl Into<String>) -> AppError {
    AppError::validation(vec![FieldError::new(name, code, message)])
}

fn check_name(name: &str) -> Result<String, AppError> {
    let name = name.trim();
    if (1..=100).contains(&name.chars().count()) && !name.chars().any(char::is_control) {
        Ok(name.to_owned())
    } else {
        Err(field("name", "invalid", "1 to 100 characters."))
    }
}

fn check_hostname(text: &str) -> Result<Option<String>, AppError> {
    let name = text.trim().trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty() {
        return Ok(None);
    }
    let ok = name.len() <= 253
        && name.split('.').all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    if ok {
        Ok(Some(name))
    } else {
        Err(field(
            "hostname",
            "invalid",
            "A host name such as ns2.example.net.",
        ))
    }
}

/// `http(s)://host[:port]`, without a path, a query or credentials.
fn check_url(text: &str) -> Result<String, AppError> {
    let url = text.trim().trim_end_matches('/');
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"));
    let ok = url.len() <= 300
        && rest.is_some_and(|r| {
            !r.is_empty()
                && !r
                    .chars()
                    .any(|c| matches!(c, '/' | '?' | '#' | '@') || c.is_whitespace())
        });
    if ok {
        Ok(url.to_owned())
    } else {
        Err(field(
            "api_url",
            "invalid",
            "The API's address: http(s)://host[:port], without a path.",
        ))
    }
}

fn check_server_id(text: &str) -> Result<String, AppError> {
    let id = text.trim();
    if (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        Ok(id.to_owned())
    } else {
        Err(field(
            "server_id",
            "invalid",
            "Letters, digits, . _ - (localhost).",
        ))
    }
}

fn check_role(text: &str) -> Result<&'static str, AppError> {
    match text {
        "primary" => Ok("primary"),
        "secondary" => Ok("secondary"),
        _ => Err(field("role", "invalid", "One of primary, secondary.")),
    }
}

fn check_key(text: &str) -> Result<SecretString, AppError> {
    let key = text.trim();
    if (1..=500).contains(&key.len()) && !key.chars().any(char::is_control) {
        Ok(SecretString::from(key.to_owned()))
    } else {
        Err(field(
            "api_key",
            "invalid",
            "The API key, 1 to 500 characters.",
        ))
    }
}

/// `None`: never; otherwise 1 to 10000.
fn check_limit(n: u32) -> Result<Option<i32>, AppError> {
    match n {
        0 => Ok(None),
        1..=10_000 => Ok(i32::try_from(n).ok()),
        _ => Err(field(
            "failure_limit",
            "out_of_range",
            "0 (never) to 10000.",
        )),
    }
}

fn write_error(err: WriteError) -> AppError {
    match err {
        WriteError::NameTaken => field("name", "taken", "Another DNS server has this name."),
        WriteError::UrlTaken => field(
            "api_url",
            "taken",
            "Another DNS server has this address and server id.",
        ),
        WriteError::Database(e) => internal(e),
    }
}

/// Reads the version of the server; 422 on `api_url` with the reason when it does not answer.
async fn reach(
    state: &DomainsState,
    url: &str,
    server_id: &str,
    key: SecretString,
) -> Result<(String, i32), AppError> {
    let provider = state.dns_factory.provider(url, server_id, key);
    probe(provider.as_ref()).await.map_err(|e| {
        field(
            "api_url",
            "unreachable",
            format!("The DNS server did not answer as expected: {e}"),
        )
    })
}

async fn view_of(state: &DomainsState, id: Uuid) -> Result<DnsServerView, AppError> {
    store::get(&state.db, id)
        .await
        .map_err(internal)?
        .map(Into::into)
        .ok_or_else(|| AppError::not_found("DNS server"))
}

async fn overview(
    state: &DomainsState,
    items: &[DnsServerView],
) -> Result<ClusterOverview, AppError> {
    Ok(ClusterOverview {
        enabled: store::cluster_enabled(&state.db).await.map_err(internal)?,
        total_servers: items.len(),
        enabled_servers: items.iter().filter(|s| s.enabled).count(),
        online_servers: items.iter().filter(|s| s.status == "online").count(),
        total_zones: store::zone_count(&state.db).await.map_err(internal)?,
    })
}

/// Every server of the cluster, and the cluster.
#[utoipa::path(
    get,
    path = "/api/v1/admin/dns/servers",
    tag = "domains",
    operation_id = "adminListDnsServers",
    security(("session" = [])),
    responses(
        (status = 200, description = "The servers, by name; API keys are never shown", body = DnsServerList),
        (status = 403, description = "`permission_denied` (needs admin.domains.read)", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
) -> Result<Json<DnsServerList>, AppError> {
    let items: Vec<DnsServerView> = store::list(&state.db)
        .await
        .map_err(internal)?
        .into_iter()
        .map(Into::into)
        .collect();
    let overview = overview(&state, &items).await?;
    Ok(Json(DnsServerList { items, overview }))
}

/// Adds a server to the cluster once it answers with its key.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/servers",
    tag = "domains",
    operation_id = "adminAddDnsServer",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = AddDnsServer,
    responses(
        (status = 201, description = "Added; with the cluster on, the zones are pushed to it", body = DnsServerView),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A field is wrong or taken, or the server did not answer (`unreachable` on api_url, with the reason)", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn add(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<AddDnsServer>,
) -> Result<(StatusCode, Json<DnsServerView>), AppError> {
    let name = check_name(&req.name)?;
    let hostname = check_hostname(req.hostname.as_deref().unwrap_or_default())?;
    let url = check_url(&req.api_url)?;
    let key = check_key(&req.api_key)?;
    let server_id = check_server_id(req.server_id.as_deref().unwrap_or("localhost"))?;
    let role = check_role(req.role.as_deref().unwrap_or("secondary"))?;
    let failure_limit = check_limit(req.failure_limit.unwrap_or(DEFAULT_FAILURE_LIMIT))?;
    let enabled = req.enabled.unwrap_or(true);
    let (version, latency_ms) = reach(&state, &url, &server_id, key.clone()).await?;
    let id = Uuid::now_v7();
    let sealed = state
        .master_key
        .seal(&store::key_context(id), key.expose_secret().as_bytes())
        .map_err(internal)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    store::insert(
        &mut tx,
        &store::NewServer {
            id,
            name: &name,
            hostname: hostname.as_deref(),
            api_url: &url,
            server_id: &server_id,
            api_key_enc: &sealed,
            role,
            enabled,
            failure_limit,
            version: &version,
            latency_ms,
        },
    )
    .await
    .map_err(write_error)?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.server_added", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "server_id": id, "name": name, "api_url": url, "role": role,
                "enabled": enabled, "version": version,
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok((StatusCode::CREATED, Json(view_of(&state, id).await?)))
}

/// Changes a server. A new address, server id or key is used only when the server answers with
/// it.
#[utoipa::path(
    patch,
    path = "/api/v1/admin/dns/servers/{id}",
    tag = "domains",
    operation_id = "adminUpdateDnsServer",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The DNS server"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = UpdateDnsServer,
    responses(
        (status = 200, description = "Changed", body = DnsServerView),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such server", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A field is wrong or taken, or the server did not answer with the new address or key", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn update(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateDnsServer>,
) -> Result<Json<DnsServerView>, AppError> {
    let current = view_of(&state, id).await?;
    let name = req.name.as_deref().map(check_name).transpose()?;
    let hostname = req.hostname.as_deref().map(check_hostname).transpose()?;
    let url = req.api_url.as_deref().map(check_url).transpose()?;
    let key = req.api_key.as_deref().map(check_key).transpose()?;
    let server_id = req.server_id.as_deref().map(check_server_id).transpose()?;
    let role = req.role.as_deref().map(check_role).transpose()?;
    let failure_limit = req.failure_limit.map(check_limit).transpose()?;
    let mut sealed = None;
    if url.is_some() || key.is_some() || server_id.is_some() {
        let key = match key {
            Some(k) => k,
            None => store::sealed_key(&state.db, id)
                .await
                .map_err(internal)?
                .and_then(|s| open_key(&state.master_key, id, &s))
                .ok_or_else(|| {
                    field(
                        "api_key",
                        "required",
                        "The kept key cannot be opened: give the key again.",
                    )
                })?,
        };
        reach(
            &state,
            url.as_deref().unwrap_or(&current.api_url),
            server_id.as_deref().unwrap_or(&current.server_id),
            key.clone(),
        )
        .await?;
        if req.api_key.is_some() {
            sealed = Some(
                state
                    .master_key
                    .seal(&store::key_context(id), key.expose_secret().as_bytes())
                    .map_err(internal)?,
            );
        }
    }
    let mut tx = state.db.begin().await.map_err(internal)?;
    store::update(
        &mut tx,
        id,
        &store::Changes {
            name: name.as_deref(),
            hostname: hostname.as_ref().map(Option::as_deref),
            api_url: url.as_deref(),
            server_id: server_id.as_deref(),
            api_key_enc: sealed.as_deref(),
            role,
            enabled: req.enabled,
            failure_limit,
        },
    )
    .await
    .map_err(write_error)?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.server_changed", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "server_id": id,
                "name": name.as_deref().unwrap_or(&current.name),
                "api_url": url,
                "new_key": req.api_key.is_some(),
                "role": role,
                "enabled": req.enabled,
                "failure_limit": req.failure_limit,
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(view_of(&state, id).await?))
}

/// Removes a server from the cluster. Its zones stay on it.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/dns/servers/{id}",
    tag = "domains",
    operation_id = "adminDeleteDnsServer",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The DNS server"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 200, description = "Removed", body = DnsServerDeleted),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such server", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn remove(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Path(id): Path<Uuid>,
) -> Result<Json<DnsServerDeleted>, AppError> {
    let mut tx = state.db.begin().await.map_err(internal)?;
    let name = store::delete(&mut tx, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::not_found("DNS server"))?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.server_deleted", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({ "server_id": id, "name": name })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(DnsServerDeleted { name }))
}

/// Asks a server for its version with its kept key, and records it when it answers.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/servers/{id}/test",
    tag = "domains",
    operation_id = "adminTestDnsServer",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "The DNS server"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 200, description = "What the test found", body = DnsServerTest),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such server", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn test(
    State(state): State<DomainsState>,
    _who: Require<DomainsManage>,
    Path(id): Path<Uuid>,
) -> Result<Json<DnsServerTest>, AppError> {
    let server = view_of(&state, id).await?;
    let Some(key) = store::sealed_key(&state.db, id)
        .await
        .map_err(internal)?
        .and_then(|s| open_key(&state.master_key, id, &s))
    else {
        return Ok(Json(DnsServerTest {
            ok: false,
            version: None,
            latency_ms: None,
            error: Some("The kept key cannot be opened: give the key again.".to_owned()),
        }));
    };
    let provider = state
        .dns_factory
        .provider(&server.api_url, &server.server_id, key);
    Ok(Json(match probe(provider.as_ref()).await {
        Ok((version, latency)) => {
            store::server_healthy(&state.db, id, &version, latency)
                .await
                .map_err(internal)?;
            DnsServerTest {
                ok: true,
                version: Some(version),
                latency_ms: Some(latency),
                error: None,
            }
        }
        Err(e) => DnsServerTest {
            ok: false,
            version: None,
            latency_ms: None,
            error: Some(e.to_string()),
        },
    }))
}

/// Turns the cluster on or off.
#[utoipa::path(
    put,
    path = "/api/v1/admin/dns/cluster",
    tag = "domains",
    operation_id = "adminSetDnsCluster",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = SetCluster,
    responses(
        (status = 200, description = "The cluster now", body = ClusterOverview),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn set_cluster(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<SetCluster>,
) -> Result<Json<ClusterOverview>, AppError> {
    let mut tx = state.db.begin().await.map_err(internal)?;
    store::set_cluster_enabled(&mut tx, req.enabled)
        .await
        .map_err(internal)?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("dns.cluster_switched", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({ "enabled": req.enabled })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    let items: Vec<DnsServerView> = store::list(&state.db)
        .await
        .map_err(internal)?
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(Json(overview(&state, &items).await?))
}
