//! The certificates of a node's services, for administrators (T05.24).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/ssl/services?node_id=` | `admin.domains.read` |
//! | PUT | `/api/v1/admin/ssl/services/{service}` | `admin.domains.manage`, sudo mode |
//! | DELETE | `/api/v1/admin/ssl/services/{service}?node_id=` | `admin.domains.manage`, sudo mode |
//!
//! Each node has three services with a certificate: `panel` (the panel's own names, served by
//! the node's web server), `mail` (the mail server) and `ftp` (the file server's FTPS). For each
//! one an administrator chooses where the certificate comes from:
//!
//! - `automatic`: the web server gets one from its issuer and renews it; for the mail and file
//!   servers that needs the server's name (pointing at the node), the mail server's own name
//!   when none is given;
//! - `custom`: an uploaded certificate and key;
//! - `domain`: the certificate a hosting account uploaded for one of its domains (stored as
//!   `custom`);
//! - `self_signed`: a new self-signed one (not for the panel).
//!
//! The choice reaches the node with the next round of the dispatcher; the list says whether the
//! node has it (`pending`, `applied`, `failed`) and what each service reported it has.
//! **Reset** goes back to the default: the web server's own certificate for the panel, a new
//! self-signed one for the mail and file servers.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::{certificates, service_certificates as store};
use builtpanel_domain::Fqdn;
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_node_protocol::CERTIFICATE_SERVICES;
use builtpanel_rbac::{
    Principal, Require, RequireRecent,
    permissions::{DomainsManage, DomainsRead},
};
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{DomainsState, internal, ssl::now};

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new()
        .route("/api/v1/admin/ssl/services", get(list))
        .route(
            "/api/v1/admin/ssl/services/{service}",
            axum::routing::put(choose).delete(reset),
        )
}

/// Which node.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NodeQuery {
    /// The node.
    pub node_id: Uuid,
}

/// The certificate a service reported it has.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceCertificateInfo {
    /// Where it came from: `automatic`, `custom` or `self_signed`.
    pub source: Option<String>,
    /// The name it is for.
    pub host: Option<String>,
    /// Who issued it.
    pub issuer: String,
    /// Valid from (Unix seconds).
    pub not_before: i64,
    /// Valid until (Unix seconds).
    pub not_after: i64,
    /// The kind of its key (`p256`, `rsa2048`...).
    pub key_type: Option<String>,
    /// The names it covers.
    pub names: Vec<String>,
}

/// One service of a node.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceCertificateView {
    /// `panel`, `mail` or `ftp`.
    pub service: String,
    /// What an administrator chose: `automatic`, `custom` or `self_signed` (none: the default).
    pub source: Option<String>,
    /// The name chosen for it.
    pub host: Option<String>,
    /// `default` (nothing chosen), `pending` (the node does not have it yet), `applied` or
    /// `failed` (the node refused it; see `error`).
    pub state: String,
    /// Why the node refused the choice, or why it cannot put it in place yet.
    pub error: Option<String>,
    /// What the service has, as the node last reported it (none: not reported, or none).
    pub certificate: Option<ServiceCertificateInfo>,
    /// When the node last reported (Unix seconds).
    pub reported_at: Option<i64>,
}

/// The services of a node.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceCertificateList {
    /// The node.
    pub node_id: Uuid,
    /// The name the node's mail server goes by, if it has one (the default name of an
    /// automatic certificate for the mail and file servers).
    pub mail_hostname: Option<String>,
    /// `panel`, `mail`, `ftp`.
    pub items: Vec<ServiceCertificateView>,
}

async fn node_exists(state: &DomainsState, node_id: Uuid) -> Result<(), AppError> {
    builtpanel_database::nodes::status_of(&state.db, node_id)
        .await
        .map_err(internal)?
        .map(|_| ())
        .ok_or_else(|| AppError::not_found("node"))
}

async fn mail_hostname(state: &DomainsState, node_id: Uuid) -> Result<Option<String>, AppError> {
    Ok(builtpanel_database::mail::server(&state.db, node_id)
        .await
        .map_err(internal)?
        .map(|s| s.hostname))
}

fn view(service: &str, row: Option<&store::ServiceCertificate>) -> ServiceCertificateView {
    let Some(row) = row else {
        return ServiceCertificateView {
            service: service.to_owned(),
            source: None,
            host: None,
            state: "default".to_owned(),
            error: None,
            certificate: None,
            reported_at: None,
        };
    };
    let state = match (&row.source, row.version > row.applied_version, &row.error) {
        (None, ..) => "default",
        (Some(_), true, _) => "pending",
        (Some(_), false, Some(_)) => "failed",
        (Some(_), false, None) => "applied",
    };
    let certificate = match (&row.issuer, row.not_before, row.not_after) {
        (Some(issuer), Some(not_before), Some(not_after)) => Some(ServiceCertificateInfo {
            source: row.reported_source.clone(),
            host: row.reported_host.clone(),
            issuer: issuer.clone(),
            not_before,
            not_after,
            key_type: row.key_type.clone(),
            names: row.names.clone(),
        }),
        _ => None,
    };
    ServiceCertificateView {
        service: service.to_owned(),
        source: row.source.clone(),
        host: row.host.clone(),
        state: state.to_owned(),
        error: row.error.clone().or_else(|| row.reported_error.clone()),
        certificate,
        reported_at: row.reported_at,
    }
}

/// The certificates of a node's services.
#[utoipa::path(
    get,
    path = "/api/v1/admin/ssl/services",
    tag = "domains",
    operation_id = "adminListServiceCertificates",
    security(("session" = [])),
    params(NodeQuery),
    responses(
        (status = 200, description = "The panel, mail and file servers", body = ServiceCertificateList),
        (status = 403, description = "`permission_denied`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<DomainsState>,
    Require(_, _): Require<DomainsRead>,
    Query(q): Query<NodeQuery>,
) -> Result<Json<ServiceCertificateList>, AppError> {
    node_exists(&state, q.node_id).await?;
    let rows = store::of_node(&state.db, q.node_id)
        .await
        .map_err(internal)?;
    Ok(Json(ServiceCertificateList {
        node_id: q.node_id,
        mail_hostname: mail_hostname(&state, q.node_id).await?,
        items: CERTIFICATE_SERVICES
            .iter()
            .map(|s| view(s, rows.iter().find(|r| r.service == *s)))
            .collect(),
    }))
}

/// A choice for one service.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChooseServiceCertificate {
    /// The node.
    pub node_id: Uuid,
    /// `automatic`, `custom`, `domain` or `self_signed`.
    pub source: String,
    /// The name (the mail and file servers; their default is the mail server's name). For
    /// `custom`, the name the certificate must cover (default: its first name).
    pub host: Option<String>,
    /// `custom`: the certificate, then the ones that vouch for it, as PEM.
    pub certificate: Option<String>,
    /// `custom`: its private key, an unprotected PKCS#8 PEM.
    #[schema(format = Password)]
    pub private_key: Option<String>,
    /// `domain`: the domain whose uploaded certificate is used.
    pub domain_id: Option<Uuid>,
}

impl std::fmt::Debug for ChooseServiceCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChooseServiceCertificate")
            .field("node_id", &self.node_id)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// The choice is saved.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceCertificateChosen {
    /// The service.
    pub service: String,
    /// What it will have: `automatic`, `custom` or `self_signed`.
    pub source: String,
    /// The name, when it has one.
    pub host: Option<String>,
    /// The choice's version; the list says when the node has it.
    pub version: i32,
}

fn bad(field: &str, code: &str, message: &str) -> AppError {
    AppError::validation(vec![FieldError::new(field, code, message)])
}

fn service_of(service: &str) -> Result<&'static str, AppError> {
    CERTIFICATE_SERVICES
        .iter()
        .find(|s| **s == service)
        .copied()
        .ok_or_else(|| AppError::not_found("service"))
}

/// A plain host name, lower-case.
fn host_of(text: &str) -> Result<String, AppError> {
    let fqdn = Fqdn::parse(text.trim()).map_err(|_| bad("host", "invalid", "Not a host name."))?;
    Ok(fqdn.as_str().to_owned())
}

/// The name for an automatic or self-signed certificate of the mail or file server: the one
/// given, else the mail server's.
async fn service_host(
    state: &DomainsState,
    node_id: Uuid,
    given: Option<&str>,
) -> Result<String, AppError> {
    match given.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => host_of(h),
        None => mail_hostname(state, node_id).await?.ok_or_else(|| {
            bad(
                "host",
                "required",
                "Name the server: this node's mail server has no name yet.",
            )
        }),
    }
}

/// Checks an uploaded certificate and its key for `host` (or the certificate's first name)
/// and seals the key for this node's service.
fn sealed_custom(
    state: &DomainsState,
    node_id: Uuid,
    service: &str,
    certificate: &str,
    key: &str,
    host: Option<&str>,
) -> Result<(String, Vec<u8>, String), AppError> {
    let host = match host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => host_of(h)?,
        None => builtpanel_pki::custom::summarize_pem(certificate)
            .and_then(|s| s.names.into_iter().find(|n| !n.starts_with("*.")))
            .ok_or_else(|| bad("host", "required", "Name the host the certificate is for."))?,
    };
    let checked = builtpanel_pki::custom::check(certificate, key, &host, now())
        .map_err(|e| bad(e.field(), e.code(), &e.to_string()))?;
    let sealed = state
        .master_key
        .seal(
            &store::key_context(node_id, service),
            checked.private_key_pem.expose_secret().as_bytes(),
        )
        .map_err(internal)?;
    Ok((checked.certificate_pem, sealed, host))
}

/// Saves a choice and writes the audit entry.
async fn save(
    state: &DomainsState,
    who: &Principal,
    choice: &store::Choice<'_>,
    action: &'static str,
) -> Result<i32, AppError> {
    let mut tx = state.db.begin().await.map_err(internal)?;
    let version = store::choose(&mut tx, choice).await.map_err(internal)?;
    builtpanel_audit::insert(
        &mut *tx,
        &AuditEntry::new(action, Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "node_id": choice.node_id,
                "service": choice.service,
                "source": choice.source,
                "host": choice.host,
            })),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(version)
}

/// Choose the certificate of one of a node's services.
#[utoipa::path(
    put,
    path = "/api/v1/admin/ssl/services/{service}",
    tag = "domains",
    operation_id = "adminSetServiceCertificate",
    security(("session" = [])),
    params(
        ("service" = String, Path, description = "`panel`, `mail` or `ftp`"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = ChooseServiceCertificate,
    responses(
        (status = 202, description = "Saved; the node gets it with the next round", body = ServiceCertificateChosen),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such service, node or domain", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`no_custom_certificate`: the domain has no uploaded certificate", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "An unknown source, a bad name, or a certificate that is refused", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn choose(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Path(service): Path<String>,
    Json(req): Json<ChooseServiceCertificate>,
) -> Result<(StatusCode, Json<ServiceCertificateChosen>), AppError> {
    let service = service_of(&service)?;
    node_exists(&state, req.node_id).await?;
    let node_id = req.node_id;
    let (source, host, chain, sealed): (&str, Option<String>, Option<String>, Option<Vec<u8>>) =
        match req.source.as_str() {
            "automatic" if service == "panel" => ("automatic", None, None, None),
            "automatic" => (
                "automatic",
                Some(service_host(&state, node_id, req.host.as_deref()).await?),
                None,
                None,
            ),
            "self_signed" if service == "panel" => {
                return Err(bad(
                    "source",
                    "not_for_panel",
                    "The panel's names cannot have a self-signed certificate.",
                ));
            }
            "self_signed" => (
                "self_signed",
                Some(service_host(&state, node_id, req.host.as_deref()).await?),
                None,
                None,
            ),
            "custom" => {
                let (Some(certificate), Some(key)) = (&req.certificate, &req.private_key) else {
                    return Err(bad(
                        "certificate",
                        "required",
                        "Give the certificate and its private key.",
                    ));
                };
                let (chain, sealed, host) = sealed_custom(
                    &state,
                    node_id,
                    service,
                    certificate,
                    key,
                    req.host.as_deref(),
                )?;
                ("custom", Some(host), Some(chain), Some(sealed))
            }
            "domain" => {
                let domain_id = req
                    .domain_id
                    .ok_or_else(|| bad("domain_id", "required", "Choose a domain."))?;
                let material = certificates::custom_material(&state.db, domain_id)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| {
                        AppError::conflict(
                            "no_custom_certificate",
                            "This domain has no uploaded certificate.",
                        )
                    })?;
                let key = state
                    .master_key
                    .open(
                        &certificates::key_context(domain_id),
                        &material.private_key_enc,
                    )
                    .map_err(internal)?;
                let key = String::from_utf8(key).map_err(internal)?;
                let (chain, sealed, host) = sealed_custom(
                    &state,
                    node_id,
                    service,
                    &material.chain_pem,
                    &key,
                    req.host.as_deref(),
                )?;
                ("custom", Some(host), Some(chain), Some(sealed))
            }
            _ => {
                return Err(bad(
                    "source",
                    "invalid",
                    "Choose automatic, custom, domain or self_signed.",
                ));
            }
        };
    let version = save(
        &state,
        &who,
        &store::Choice {
            node_id,
            service,
            source,
            host: host.as_deref(),
            chain_pem: chain.as_deref(),
            private_key_enc: sealed.as_deref(),
        },
        "ssl.service_certificate_set",
    )
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(ServiceCertificateChosen {
            service: service.to_owned(),
            source: source.to_owned(),
            host,
            version,
        }),
    ))
}

/// Put a service back on its default certificate: the web server's own for the panel, a new
/// self-signed one for the mail and file servers.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/ssl/services/{service}",
    tag = "domains",
    operation_id = "adminResetServiceCertificate",
    security(("session" = [])),
    params(
        ("service" = String, Path, description = "`panel`, `mail` or `ftp`"),
        NodeQuery,
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 202, description = "Saved; the node gets it with the next round", body = ServiceCertificateChosen),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such service or node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "The mail or file server has no name to make a certificate for", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn reset(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Path(service): Path<String>,
    Query(q): Query<NodeQuery>,
) -> Result<(StatusCode, Json<ServiceCertificateChosen>), AppError> {
    let service = service_of(&service)?;
    node_exists(&state, q.node_id).await?;
    let (source, host) = if service == "panel" {
        ("automatic", None)
    } else {
        // The name it had, else the one it reported, else the mail server's.
        let rows = store::of_node(&state.db, q.node_id)
            .await
            .map_err(internal)?;
        let had = rows
            .into_iter()
            .find(|r| r.service == service)
            .and_then(|r| r.host.or(r.reported_host))
            .filter(|h| Fqdn::parse(h).is_ok_and(|f| f.as_str() == h.as_str()));
        let host = match had {
            Some(h) => h,
            None => service_host(&state, q.node_id, None).await?,
        };
        ("self_signed", Some(host))
    };
    let version = save(
        &state,
        &who,
        &store::Choice {
            node_id: q.node_id,
            service,
            source,
            host: host.as_deref(),
            chain_pem: None,
            private_key_enc: None,
        },
        "ssl.service_certificate_reset",
    )
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(ServiceCertificateChosen {
            service: service.to_owned(),
            source: source.to_owned(),
            host,
            version,
        }),
    ))
}
