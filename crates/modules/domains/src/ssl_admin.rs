//! The panel's certificates at a glance, for administrators (T05.21).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/ssl/certificates` | `admin.domains.read` |
//! | POST | `/api/v1/admin/ssl/renew` | `admin.domains.manage` |
//! | POST | `/api/v1/admin/ssl/install-missing` | `admin.domains.manage` |
//! | PUT | `/api/v1/admin/ssl/auto` | `admin.domains.manage`, sudo mode |
//! | GET | `/api/v1/admin/ssl/logs` | `admin.domains.read` |
//! | POST | `/api/v1/admin/ssl/revoke` | `admin.domains.manage`, sudo mode |
//!
//! Every domain of every hosting account that has its containers, by name, with the
//! certificate its web server holds (or `none` yet): who issued it, until when, its key and the
//! names it covers. Filters: text in the name, the state (`none`, `valid`, `expiring`,
//! `expired`) and the kind (`acme`, `custom`).
//!
//! **Renewing** asks each domain's node to get a new certificate at once (its web server forgets
//! the one it holds and asks the issuer again; a name with none yet is asked for now instead of
//! at the next retry), in one operation per node. Uploaded certificates and domains without
//! automatic SSL are left out and listed back. **Install missing** does the same for every
//! active domain that has no certificate or one that has ended.
//!
//! **Automatic SSL** can be turned off per domain: the web server then gets no certificate for
//! it, the name answers over plain HTTP only, forced HTTPS is not applied, and the automatic
//! certificate it had is forgotten. Turning it on gets one again. It goes to the node with the
//! account's routes.
//!
//! **Revoking** (T05.26) tells the CA that one domain's automatic certificate must no longer be
//! trusted (its key leaked, it is replaced, the name is given up), with the web server's own
//! account at that CA, and then gets it a new certificate at once. Only certificates from Let's
//! Encrypt and ZeroSSL can be revoked; uploaded ones are refused. The node answers within a few
//! seconds, or the request gets `202` with the operation to follow.
//!
//! **The SSL log** is what a node's web server wrote about getting, renewing and keeping
//! certificates (T05.23), newest first, for one domain or for all of a node, read from the node
//! at the moment it is asked. A node that is slow to answer gets `202` with the operation; asking
//! again reads it again.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post, put},
};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::{
    certificates::{self, OverviewFilter, Target},
    operations::{self, EnqueueError, NewOperation},
};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_node_protocol::{
    MAX_RENEW_HOSTS, MAX_TLS_LOG_ENTRIES, Operation, Output, RevocationReason,
};
use builtpanel_rbac::{
    Principal, Require, RequireRecent,
    permissions::{DomainsManage, DomainsRead},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{
    DomainsState, internal,
    ssl::{EXPIRING_DAYS, SslView, now},
};

/// Most entries on one page.
const MAX_LIMIT: i64 = 200;

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new()
        .route("/api/v1/admin/ssl/certificates", get(list))
        .route("/api/v1/admin/ssl/renew", post(renew))
        .route("/api/v1/admin/ssl/install-missing", post(install_missing))
        .route("/api/v1/admin/ssl/auto", put(set_auto))
        .route("/api/v1/admin/ssl/logs", get(logs))
        .route("/api/v1/admin/ssl/revoke", post(revoke))
}

/// Most domains one request names.
const MAX_DOMAINS: usize = 500;

/// Filters and paging of the overview.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OverviewQuery {
    /// Entries per page, 1..=200 (default 50).
    pub limit: Option<String>,
    /// Entries to skip (default 0).
    pub offset: Option<String>,
    /// Text to find in the domain's name.
    pub q: Option<String>,
    /// Only this state: `none`, `valid`, `expiring` or `expired`.
    pub state: Option<String>,
    /// Only this kind: `acme` (obtained automatically) or `custom` (uploaded).
    pub kind: Option<String>,
}

/// One domain and its certificate.
#[derive(Debug, Serialize, ToSchema)]
pub struct CertificateEntry {
    /// The domain's id.
    pub domain_id: Uuid,
    /// The domain.
    #[schema(example = "example.com")]
    pub domain: String,
    /// `primary`, `addon`, `sub` or `alias`.
    pub domain_kind: String,
    /// `active` or `suspended`.
    pub domain_status: String,
    /// The hosting account's system name.
    pub username: String,
    /// The node the account is on.
    pub node_id: Uuid,
    /// Whether the web server gets a certificate for it (an administrator may turn it off).
    pub auto_ssl: bool,
    /// Its certificate (`state` `none` when it has none yet).
    pub ssl: SslView,
}

/// A page of the overview.
#[derive(Debug, Serialize, ToSchema)]
pub struct CertificateList {
    /// The domains on this page.
    pub items: Vec<CertificateEntry>,
    /// How many match in all.
    pub total: i64,
}

fn number(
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

/// Every domain with its certificate.
#[utoipa::path(
    get,
    path = "/api/v1/admin/ssl/certificates",
    tag = "domains",
    operation_id = "adminListCertificates",
    security(("session" = [])),
    params(OverviewQuery),
    responses(
        (status = 200, description = "A page of domains and their certificates", body = CertificateList),
        (status = 403, description = "`permission_denied` (needs admin.domains.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid paging or filter", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
    Query(q): Query<OverviewQuery>,
) -> Result<Json<CertificateList>, AppError> {
    let mut errors = Vec::new();
    let limit = number(&mut errors, "limit", q.limit.as_deref(), 50, MAX_LIMIT, 1);
    let offset = number(&mut errors, "offset", q.offset.as_deref(), 0, 10_000_000, 0);
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if search.is_some_and(|s| s.chars().count() > 100) {
        errors.push(FieldError::new("q", "too_long", "At most 100 characters."));
    }
    let state_filter = q.state.as_deref().filter(|s| !s.is_empty());
    if state_filter.is_some_and(|s| !matches!(s, "none" | "valid" | "expiring" | "expired")) {
        errors.push(FieldError::new(
            "state",
            "invalid",
            "One of none, valid, expiring, expired.",
        ));
    }
    let kind = q.kind.as_deref().filter(|s| !s.is_empty());
    if kind.is_some_and(|k| !matches!(k, "acme" | "custom")) {
        errors.push(FieldError::new("kind", "invalid", "One of acme, custom."));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    let (rows, total) = certificates::overview(
        &state.db,
        &OverviewFilter {
            search,
            state: state_filter,
            kind,
            expiring_days: i32::try_from(EXPIRING_DAYS).unwrap_or(14),
        },
        limit,
        offset,
    )
    .await
    .map_err(internal)?;
    let at = now();
    Ok(Json(CertificateList {
        items: rows
            .into_iter()
            .map(|r| CertificateEntry {
                domain_id: r.domain_id,
                domain: r.fqdn,
                domain_kind: r.domain_kind,
                domain_status: r.domain_status,
                username: r.tenant_username,
                node_id: r.node_id,
                auto_ssl: r.auto_ssl,
                ssl: r
                    .certificate
                    .map_or_else(SslView::none, |c| SslView::of(c, at)),
            })
            .collect(),
        total,
    }))
}

/// Domains to act on.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DomainIds {
    /// The domains' ids (1 to 500).
    pub domain_ids: Vec<Uuid>,
}

/// Automatic SSL for some domains.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetAutoSsl {
    /// The domains' ids (1 to 500).
    pub domain_ids: Vec<Uuid>,
    /// On (the web server gets certificates for them) or off.
    pub enabled: bool,
}

/// One node's renewal.
#[derive(Debug, Serialize, ToSchema)]
pub struct QueuedRenewal {
    /// The node.
    pub node_id: Uuid,
    /// The operation that renews them (see the operations list).
    pub operation_id: Uuid,
    /// How many names it renews.
    pub domains: usize,
}

/// A domain that was left out, and why.
#[derive(Debug, Serialize, ToSchema)]
pub struct SkippedDomain {
    /// The domain's id.
    pub domain_id: Uuid,
    /// The domain (empty when it was not found).
    pub domain: String,
    /// `not_found` (no such domain, or its account has no containers), `custom` (it has an
    /// uploaded certificate) or `auto_ssl_off`.
    pub reason: String,
}

/// What a renewal asked for.
#[derive(Debug, Serialize, ToSchema)]
pub struct RenewQueued {
    /// One operation per node (and per 500 names).
    pub queued: Vec<QueuedRenewal>,
    /// The domains left out.
    pub skipped: Vec<SkippedDomain>,
}

/// What changed.
#[derive(Debug, Serialize, ToSchema)]
pub struct AutoSslSet {
    /// How many domains changed (the others already were so).
    pub changed: usize,
}

fn check_ids(ids: &[Uuid]) -> Result<(), AppError> {
    if ids.is_empty() || ids.len() > MAX_DOMAINS {
        return Err(AppError::validation(vec![FieldError::new(
            "domain_ids",
            "out_of_range",
            "Name 1 to 500 domains.",
        )]));
    }
    Ok(())
}

/// Sends one renewal per node (and per [`MAX_RENEW_HOSTS`] names) for `targets`, writes one
/// audit entry, and lists what was left out.
async fn queue_renewals(
    state: &DomainsState,
    who: &Principal,
    targets: Vec<Target>,
    mut skipped: Vec<SkippedDomain>,
    action: &'static str,
) -> Result<RenewQueued, AppError> {
    let mut by_node: BTreeMap<Uuid, Vec<String>> = BTreeMap::new();
    for t in targets {
        let reason = if t.kind.as_deref() == Some("custom") {
            Some("custom")
        } else if !t.auto_ssl {
            Some("auto_ssl_off")
        } else {
            None
        };
        match reason {
            Some(reason) => skipped.push(SkippedDomain {
                domain_id: t.domain_id,
                domain: t.fqdn,
                reason: reason.to_owned(),
            }),
            None => by_node.entry(t.node_id).or_default().push(t.fqdn),
        }
    }
    let mut tx = state.db.begin().await.map_err(internal)?;
    let mut queued = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for (node_id, hosts) in by_node {
        for chunk in hosts.chunks(MAX_RENEW_HOSTS) {
            let op = Operation::RenewCertificates {
                hosts: chunk.to_vec(),
            };
            let payload = serde_json::to_value(&op).map_err(internal)?;
            let key = format!("renewcerts:{}", Uuid::now_v7().simple());
            let done = operations::enqueue_in(
                &mut tx,
                &NewOperation {
                    node_id,
                    kind: op.type_name(),
                    tenant_id: None,
                    payload: &payload,
                    idempotency_key: &key,
                    created_by: Some(who.account_id()),
                    ttl_secs: 3600,
                    max_attempts: 3,
                },
            )
            .await
            .map_err(|e| match e {
                EnqueueError::UnknownNode => {
                    AppError::conflict("node_unavailable", "A node of these domains is gone.")
                }
                other => internal(other),
            })?;
            queued.push(QueuedRenewal {
                node_id,
                operation_id: done.operation().id,
                domains: chunk.len(),
            });
            names.extend(chunk.iter().cloned());
        }
    }
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new(action, Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "count": names.len(),
                "domains": names.iter().take(50).collect::<Vec<_>>(),
                "skipped": skipped.len(),
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(RenewQueued { queued, skipped })
}

/// Get new certificates for some domains at once.
#[utoipa::path(
    post,
    path = "/api/v1/admin/ssl/renew",
    tag = "domains",
    operation_id = "adminRenewCertificates",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = DomainIds,
    responses(
        (status = 202, description = "Queued, one operation per node; what was left out", body = RenewQueued),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`node_unavailable`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "No domains, or more than 500", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn renew(
    State(state): State<DomainsState>,
    Require(who, _): Require<DomainsManage>,
    Json(req): Json<DomainIds>,
) -> Result<(StatusCode, Json<RenewQueued>), AppError> {
    check_ids(&req.domain_ids)?;
    let targets = certificates::targets(&state.db, &req.domain_ids)
        .await
        .map_err(internal)?;
    let skipped = req
        .domain_ids
        .iter()
        .filter(|id| !targets.iter().any(|t| t.domain_id == **id))
        .map(|id| SkippedDomain {
            domain_id: *id,
            domain: String::new(),
            reason: "not_found".to_owned(),
        })
        .collect();
    let done = queue_renewals(&state, &who, targets, skipped, "ssl.renew_requested").await?;
    Ok((StatusCode::ACCEPTED, Json(done)))
}

/// Get a certificate for every active domain that has none (or one that has ended).
#[utoipa::path(
    post,
    path = "/api/v1/admin/ssl/install-missing",
    tag = "domains",
    operation_id = "adminInstallMissingCertificates",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses(
        (status = 202, description = "Queued, one operation per node (at most 5000 domains a call)", body = RenewQueued),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`node_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn install_missing(
    State(state): State<DomainsState>,
    Require(who, _): Require<DomainsManage>,
) -> Result<(StatusCode, Json<RenewQueued>), AppError> {
    let targets = certificates::missing(&state.db, 5000)
        .await
        .map_err(internal)?;
    let done = queue_renewals(&state, &who, targets, Vec::new(), "ssl.install_missing").await?;
    Ok((StatusCode::ACCEPTED, Json(done)))
}

/// Turn automatic SSL on or off for some domains.
#[utoipa::path(
    put,
    path = "/api/v1/admin/ssl/auto",
    tag = "domains",
    operation_id = "adminSetAutoSsl",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = SetAutoSsl,
    responses(
        (status = 200, description = "Saved; the nodes get it with the routes", body = AutoSslSet),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "No domains, or more than 500", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn set_auto(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<SetAutoSsl>,
) -> Result<Json<AutoSslSet>, AppError> {
    check_ids(&req.domain_ids)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let changed = certificates::set_auto_ssl(&mut tx, &req.domain_ids, req.enabled)
        .await
        .map_err(internal)?;
    if !changed.is_empty() {
        builtpanel_audit::insert(
            &mut *tx,
            &AuditEntry::new("ssl.auto_ssl_changed", Outcome::Success)
                .actor(who.account_id())
                .metadata(serde_json::json!({
                    "enabled": req.enabled,
                    "count": changed.len(),
                    "domains": changed.iter().take(50).map(|c| c.1.as_str()).collect::<Vec<_>>(),
                })),
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(AutoSslSet {
        changed: changed.len(),
    }))
}

/// How long a request waits for the node's answer before it gets `202`.
const LOG_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

/// The operation once it has ended (succeeded or failed), looking every 60 ms for at most
/// `wait`; `None` when it is still under way then (or is gone).
async fn wait_until_done(
    pool: &builtpanel_database::sqlx::PgPool,
    id: Uuid,
    wait: std::time::Duration,
) -> Result<Option<operations::Operation>, builtpanel_database::sqlx::Error> {
    let started = std::time::Instant::now();
    loop {
        let Some(row) = operations::get(pool, id).await? else {
            return Ok(None);
        };
        if matches!(
            row.status,
            operations::Status::Succeeded | operations::Status::Failed
        ) {
            return Ok(Some(row));
        }
        if started.elapsed() >= wait {
            return Ok(None);
        }
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    }
}

/// Which part of the SSL log.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SslLogQuery {
    /// Only what is about this domain; it also names the node. One of `domain` and `node_id`
    /// is needed.
    pub domain: Option<String>,
    /// The node whose log is read, when no domain is given.
    pub node_id: Option<Uuid>,
    /// Entries before this time (Unix milliseconds) are left out (default: all there are).
    pub since_ms: Option<i64>,
    /// At most this many, 1..=500 (default 100).
    pub limit: Option<u32>,
}

/// One thing a web server did or failed to do about a certificate.
#[derive(Debug, Serialize, ToSchema)]
pub struct SslLogEntry {
    /// When (Unix milliseconds).
    pub at_ms: i64,
    /// `debug`, `info`, `warn` or `error`.
    pub level: String,
    /// The part of the web server that wrote it (`tls.obtain`, `tls.renew`, ...).
    pub logger: String,
    /// The name it is about, when it names one.
    pub domain: Option<String>,
    /// What happened.
    pub message: String,
    /// Why it failed, when it did.
    pub error: Option<String>,
}

/// A node's SSL log.
#[derive(Debug, Serialize, ToSchema)]
pub struct SslLog {
    /// The node read.
    pub node_id: Uuid,
    /// Whether the node's web server keeps the log (an older node or one without a web
    /// server does not).
    pub available: bool,
    /// Newest first.
    pub entries: Vec<SslLogEntry>,
    /// More was there than asked for, or the log did not reach back to `since_ms`.
    pub partial: bool,
}

/// The node is slow to answer.
#[derive(Debug, Serialize, ToSchema)]
pub struct SslLogPending {
    /// The read that is under way; ask again for its answer.
    pub operation_id: Uuid,
}

/// What a node's web server logged about certificates.
#[utoipa::path(
    get,
    path = "/api/v1/admin/ssl/logs",
    tag = "domains",
    operation_id = "adminSslLog",
    security(("session" = [])),
    params(SslLogQuery),
    responses(
        (status = 200, description = "The entries, newest first", body = SslLog),
        (status = 202, description = "The node is slow; ask again", body = SslLogPending),
        (status = 403, description = "`permission_denied`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain or node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Neither a domain nor a node, or a number out of range", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`node_unavailable`: the node could not read it", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn logs(
    State(state): State<DomainsState>,
    Require(who, _): Require<DomainsRead>,
    Query(q): Query<SslLogQuery>,
) -> Result<axum::response::Response, AppError> {
    use axum::response::IntoResponse as _;
    let limit = q.limit.unwrap_or(100);
    let mut errors = Vec::new();
    if !(1..=MAX_TLS_LOG_ENTRIES).contains(&limit) {
        errors.push(FieldError::new(
            "limit",
            "out_of_range",
            "Between 1 and 500 entries.",
        ));
    }
    if q.since_ms.is_some_and(|t| t < 0) {
        errors.push(FieldError::new(
            "since_ms",
            "out_of_range",
            "A time after 1970.",
        ));
    }
    let host = match q.domain.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => match builtpanel_domain::Fqdn::parse(d) {
            Ok(f) => Some(f),
            Err(_) => {
                errors.push(FieldError::new("domain", "invalid", "Not a domain name."));
                None
            }
        },
        None => None,
    };
    if q.domain.as_deref().map(str::trim).is_none_or(str::is_empty) && q.node_id.is_none() {
        errors.push(FieldError::new(
            "domain",
            "required",
            "Name a domain or a node.",
        ));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    let node_id = match &host {
        Some(fqdn) => {
            let domain = builtpanel_database::domains::find(&state.db, fqdn)
                .await
                .map_err(internal)?
                .ok_or_else(|| AppError::not_found("domain"))?;
            certificates::targets(&state.db, &[domain.id])
                .await
                .map_err(internal)?
                .into_iter()
                .next()
                .map(|t| t.node_id)
                .ok_or_else(|| AppError::not_found("domain"))?
        }
        None => q.node_id.ok_or_else(|| AppError::not_found("node"))?,
    };
    let op = Operation::ReadTlsLog {
        host: host.map(|f| f.as_str().to_owned()),
        since_ms: q.since_ms.unwrap_or(0),
        limit,
    };
    let payload = serde_json::to_value(&op).map_err(internal)?;
    let queued = operations::enqueue(
        &state.db,
        &NewOperation {
            node_id,
            kind: op.type_name(),
            tenant_id: None,
            payload: &payload,
            idempotency_key: &format!("tlslog:{}", Uuid::now_v7().simple()),
            created_by: Some(who.account_id()),
            ttl_secs: 60,
            max_attempts: 1,
        },
    )
    .await
    .map_err(|e| match e {
        EnqueueError::UnknownNode => AppError::not_found("node"),
        other => internal(other),
    })?;
    let id = queued.operation().id;
    let Some(row) = wait_until_done(&state.db, id, LOG_WAIT)
        .await
        .map_err(internal)?
    else {
        return Ok((
            StatusCode::ACCEPTED,
            Json(SslLogPending { operation_id: id }),
        )
            .into_response());
    };
    if row.status != operations::Status::Succeeded {
        return Err(AppError::unavailable(
            "node_unavailable",
            "The node could not read its SSL log.",
        ));
    }
    let Some(Output::TlsLog {
        available,
        entries,
        partial,
    }) = row.output.and_then(|o| serde_json::from_value(o).ok())
    else {
        return Err(internal(std::io::Error::other("an unreadable answer")));
    };
    Ok(Json(SslLog {
        node_id,
        available,
        entries: entries
            .into_iter()
            .map(|e| SslLogEntry {
                at_ms: e.at_ms,
                level: e.level,
                logger: e.logger,
                domain: e.host,
                message: e.message,
                error: e.error,
            })
            .collect(),
        partial,
    })
    .into_response())
}

/// How long a revocation waits for the node (which waits for the CA) before it gets `202`.
const REVOKE_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Which certificate to revoke, and why.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RevokeRequest {
    /// The domain whose certificate it is.
    pub domain_id: Uuid,
    /// Why, as the CA is told.
    pub reason: RevokeReason,
}

/// Why a certificate is revoked (RFC 5280 reasons an ACME CA takes from a subscriber).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RevokeReason {
    /// No reason given.
    Unspecified,
    /// Its private key was seen by someone who should not have it.
    KeyCompromise,
    /// The site's details in it changed.
    AffiliationChanged,
    /// Another certificate replaces it.
    Superseded,
    /// The name is no longer used.
    CessationOfOperation,
}

impl From<RevokeReason> for RevocationReason {
    fn from(r: RevokeReason) -> Self {
        match r {
            RevokeReason::Unspecified => Self::Unspecified,
            RevokeReason::KeyCompromise => Self::KeyCompromise,
            RevokeReason::AffiliationChanged => Self::AffiliationChanged,
            RevokeReason::Superseded => Self::Superseded,
            RevokeReason::CessationOfOperation => Self::CessationOfOperation,
        }
    }
}

/// A revoked certificate.
#[derive(Debug, Serialize, ToSchema)]
pub struct Revoked {
    /// The domain.
    pub domain: String,
    /// The CA's folder name in the web server's storage.
    pub issuer: String,
    /// The web server is getting a new certificate now.
    pub renewing: bool,
}

/// The node has not answered yet.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevokePending {
    /// The operation (see the operations list).
    pub operation_id: Uuid,
}

/// Revoke one domain's automatic certificate and get it a new one.
#[utoipa::path(
    post,
    path = "/api/v1/admin/ssl/revoke",
    tag = "domains",
    operation_id = "adminRevokeCertificate",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = RevokeRequest,
    responses(
        (status = 200, description = "Revoked; a new certificate is being obtained", body = Revoked),
        (status = 202, description = "The node has not answered yet", body = RevokePending),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain, or its account has no containers", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`node_unavailable`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "An uploaded certificate, automatic SSL off, or the node or CA refused (`refused_by_node`)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`node_failed`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn revoke(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<RevokeRequest>,
) -> Result<axum::response::Response, AppError> {
    use axum::response::IntoResponse as _;
    let target = certificates::targets(&state.db, &[req.domain_id])
        .await
        .map_err(internal)?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::not_found("domain"))?;
    let refused = |code: &str, message: &str| {
        AppError::validation(vec![FieldError::new("domain_id", code, message)])
    };
    if target.kind.as_deref() == Some("custom") {
        return Err(refused(
            "custom_certificate",
            "An uploaded certificate is revoked through whoever issued it.",
        ));
    }
    if !target.auto_ssl {
        return Err(refused(
            "auto_ssl_off",
            "Automatic SSL is off for this domain.",
        ));
    }
    let op = Operation::RevokeCertificate {
        host: target.fqdn.clone(),
        reason: req.reason.into(),
    };
    let payload = serde_json::to_value(&op).map_err(internal)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let queued = operations::enqueue_in(
        &mut tx,
        &NewOperation {
            node_id: target.node_id,
            kind: op.type_name(),
            tenant_id: None,
            payload: &payload,
            idempotency_key: &format!("revokecert:{}", Uuid::now_v7().simple()),
            created_by: Some(who.account_id()),
            ttl_secs: 600,
            max_attempts: 1,
        },
    )
    .await
    .map_err(|e| match e {
        EnqueueError::UnknownNode => {
            AppError::conflict("node_unavailable", "The domain's node is gone.")
        }
        other => internal(other),
    })?;
    let id = queued.operation().id;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new("ssl.revoke_requested", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "domain": target.fqdn,
                "reason": req.reason,
                "operation_id": id,
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    let Some(row) = wait_until_done(&state.db, id, REVOKE_WAIT)
        .await
        .map_err(internal)?
    else {
        return Ok((
            StatusCode::ACCEPTED,
            Json(RevokePending { operation_id: id }),
        )
            .into_response());
    };
    if row.status != operations::Status::Succeeded {
        let error = row.error.unwrap_or_default();
        let message = error["message"].as_str().unwrap_or_default();
        return Err(if error["code"] == "invalid_arguments" {
            refused("refused_by_node", &format!("It was refused: {message}."))
        } else {
            AppError::unavailable(
                "node_failed",
                "The node could not revoke it; try again in a moment.",
            )
        });
    }
    let Some(Output::CertificateRevoked {
        issuer, renewing, ..
    }) = row.output.and_then(|o| serde_json::from_value(o).ok())
    else {
        return Err(internal(std::io::Error::other("an unreadable answer")));
    };
    Ok(Json(Revoked {
        domain: target.fqdn,
        issuer,
        renewing,
    })
    .into_response())
}
