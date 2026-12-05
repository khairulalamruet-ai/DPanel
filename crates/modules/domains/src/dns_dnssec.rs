//! DNSSEC of a domain's zone (T21.08).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/domains/{id}/dns/dnssec` | `admin.domains.read` |
//! | POST | `/api/v1/admin/domains/{id}/dns/dnssec` | `admin.domains.manage` |
//! | DELETE | `/api/v1/admin/domains/{id}/dns/dnssec` | `admin.domains.manage`, sudo mode |
//! | PATCH, DELETE | `/api/v1/admin/domains/{id}/dns/dnssec/keys/{key_id}` | `admin.domains.manage`, sudo mode |
//! | POST | `/api/v1/admin/dns/dnssec` | `admin.domains.manage`, sudo mode |
//! | GET, POST, DELETE | `/api/v1/client/domains/{id}/dns/dnssec` | the owner (changes need the `dnssec` feature) |
//! | PATCH, DELETE | `/api/v1/client/domains/{id}/dns/dnssec/keys/{key_id}` | the owner, the `dnssec` feature |
//!
//! **Making a key** signs the zone: a CSK (one key for both jobs, the default) or a KSK and a
//! ZSK, with ECDSA P-256 (13, the default), ECDSA P-384 (14), RSA/SHA-256 (8) or RSA/SHA-512
//! (10), active or not. The DNS server makes the key; the panel keeps a copy with the private
//! part sealed, so the same key can later be put on another server. The answer gives the DS
//! records to hand to the registrar.
//!
//! **Reading** lists the keys and asks the public DNS whether the parent zone holds a DS for one
//! of them: `present`, `absent`, `other` (a DS for a key that is not here: the domain does not
//! resolve for validating resolvers) or `unknown` (no answer).
//!
//! **Turning DNSSEC off** removes every key. If the parent still has a DS the domain stops
//! resolving, so the DS must be removed at the registrar first; the answer says when one is
//! still there. Keys can also be turned on and off, or removed, one at a time (a rollover).
//!
//! The zone must be on the DNS server (`active`); without a DNS server set up the changes answer
//! 409 `dns_not_configured`.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{patch, post},
};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_database::{
    dns::{self as zones, Zone},
    dns_keys::{self as store, Key},
    plans,
};
use builtpanel_dns::{
    DnsError, DnsProvider,
    dnssec::{Algorithm, KeyType, NewKey},
};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{
    Principal, Require, RequireRecent,
    permissions::{DomainsManage, DomainsRead},
};
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    DomainsState, Hosting, client_hosting, dns_admin::check_zone_ids, internal, owned_domain,
    records::zone_of, tenant_of_domain,
};

/// Routes for administrators.
pub fn admin_router() -> Router<DomainsState> {
    Router::new()
        .route(
            "/api/v1/admin/domains/{id}/dns/dnssec",
            axum::routing::get(admin_get)
                .post(admin_add)
                .delete(admin_disable),
        )
        .route(
            "/api/v1/admin/domains/{id}/dns/dnssec/keys/{key_id}",
            patch(admin_set_key).delete(admin_delete_key),
        )
        .route("/api/v1/admin/dns/dnssec", post(admin_bulk))
}

/// Routes for clients.
pub fn client_router() -> Router<DomainsState> {
    Router::new()
        .route(
            "/api/v1/client/domains/{id}/dns/dnssec",
            axum::routing::get(client_get)
                .post(client_add)
                .delete(client_disable),
        )
        .route(
            "/api/v1/client/domains/{id}/dns/dnssec/keys/{key_id}",
            patch(client_set_key).delete(client_delete_key),
        )
}

/// One key.
#[derive(Debug, Serialize, ToSchema)]
pub struct DnssecKeyView {
    /// Id.
    pub id: Uuid,
    /// `csk`, `ksk` or `zsk`.
    pub key_type: String,
    /// `ECDSAP256SHA256`, `ECDSAP384SHA384`, `RSASHA256` or `RSASHA512`.
    pub algorithm: String,
    /// The algorithm's number (13, 14, 8, 10).
    pub algorithm_number: u8,
    /// Whether it signs.
    pub active: bool,
    /// Its key tag.
    pub key_tag: i32,
    /// The DNSKEY record's data.
    pub dnskey: String,
    /// The DS records to give the registrar (none for a ZSK).
    pub ds: Vec<String>,
    /// When it was made (Unix seconds).
    pub created_at: i64,
}

/// The DNSSEC of a zone.
#[derive(Debug, Serialize, ToSchema)]
pub struct DnssecView {
    /// The zone.
    #[schema(example = "example.com")]
    pub zone: String,
    /// Whether the zone has keys.
    pub enabled: bool,
    /// Whether the account may change it (the plan has the `dnssec` feature); always true for
    /// administrators.
    pub allowed: bool,
    /// Its keys, oldest first.
    pub keys: Vec<DnssecKeyView>,
    /// What the parent zone holds: `present` (a DS for one of these keys), `absent`, `other`
    /// (DS records for keys that are not here) or `unknown` (the DNS did not answer).
    pub parent_ds: String,
}

/// A key (or a pair) to make.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddDnssecKey {
    /// `csk` (default: one key for both jobs) or `ksk_zsk` (a pair).
    pub key_type: Option<String>,
    /// `ECDSAP256SHA256` (default), `ECDSAP384SHA384`, `RSASHA256` or `RSASHA512` (or 13, 14,
    /// 8, 10).
    pub algorithm: Option<String>,
    /// Whether it signs at once (default true).
    pub active: Option<bool>,
}

/// A key turned on or off.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetDnssecKey {
    /// Whether it signs.
    pub active: bool,
}

/// Zones to sign.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BulkDnssec {
    /// 1 to 500 zone ids; zones that are signed already are left as they are.
    pub zone_ids: Vec<Uuid>,
    /// The algorithm of their CSK (default `ECDSAP256SHA256`).
    pub algorithm: Option<String>,
}

/// What signing many zones did.
#[derive(Debug, Serialize, ToSchema)]
pub struct BulkDnssecDone {
    /// Zones signed now.
    pub signed: Vec<String>,
    /// Zones left out, with why (`signed_already`, `not_on_server`, `not_found` or the server's
    /// words).
    pub skipped: Vec<BulkSkipped>,
}

/// A zone left out.
#[derive(Debug, Serialize, ToSchema)]
pub struct BulkSkipped {
    /// The zone's id.
    pub zone_id: Uuid,
    /// Why.
    pub reason: String,
}

/// After turning DNSSEC off.
#[derive(Debug, Serialize, ToSchema)]
pub struct DnssecDisabled {
    /// How many keys were removed.
    pub removed: u64,
    /// Whether the parent zone still holds a DS: then the domain does not resolve for
    /// validating resolvers until it is removed at the registrar.
    pub parent_ds_remains: bool,
}

fn view(key: Key) -> DnssecKeyView {
    DnssecKeyView {
        algorithm_number: Algorithm::parse(&key.algorithm).map_or(0, Algorithm::number),
        id: key.id,
        key_type: key.key_type,
        algorithm: key.algorithm,
        active: key.active,
        key_tag: key.key_tag,
        dnskey: key.dnskey,
        ds: key.ds,
        created_at: key.created_at,
    }
}

fn provider(state: &DomainsState) -> Result<Arc<dyn DnsProvider>, AppError> {
    state.dns.clone().ok_or_else(|| {
        AppError::conflict(
            "dns_not_configured",
            "No DNS server is set up (dns.powerdns_url), so zones cannot be signed.",
        )
    })
}

fn server_error(e: &DnsError) -> AppError {
    match e {
        DnsError::Unavailable(_) => AppError::unavailable(
            "dns_unavailable",
            format!("The DNS server did not answer: {e}"),
        ),
        DnsError::Rejected(_) => {
            AppError::conflict("dns_refused", format!("The DNS server refused: {e}"))
        }
    }
}

fn on_server(zone: &Zone) -> Result<(), AppError> {
    if zone.status == "active" {
        Ok(())
    } else {
        Err(AppError::conflict(
            "zone_not_on_server",
            "The zone is not on the DNS server yet (or the server refused it); sign it once it is.",
        ))
    }
}

async fn require_feature(state: &DomainsState, hosting: &Hosting) -> Result<(), AppError> {
    if plans::includes_feature(&state.db, hosting.plan.id, "dnssec")
        .await
        .map_err(internal)?
    {
        Ok(())
    } else {
        Err(AppError::forbidden(
            "feature_disabled",
            "DNSSEC is not included in this plan.",
        ))
    }
}

/// The zone of a domain of the account.
async fn zone(state: &DomainsState, hosting: &Hosting, domain_id: Uuid) -> Result<Zone, AppError> {
    let domain = owned_domain(state, hosting.tenant.id, domain_id).await?;
    zone_of(state, domain_id, domain.domain.kind).await
}

/// What the parent holds, from the key tags of this zone's KSKs and CSKs.
async fn parent_ds(state: &DomainsState, zone: &str, keys: &[Key]) -> &'static str {
    match state.resolver.lookup_ds_tags(zone).await {
        Err(_) => "unknown",
        Ok(tags) if tags.is_empty() => "absent",
        Ok(tags) => {
            let ours = keys
                .iter()
                .filter(|k| k.key_type != "zsk")
                .any(|k| tags.iter().any(|t| i32::from(*t) == k.key_tag));
            if ours { "present" } else { "other" }
        }
    }
}

async fn read(
    state: &DomainsState,
    hosting: &Hosting,
    domain_id: Uuid,
    allowed: bool,
) -> Result<Json<DnssecView>, AppError> {
    let zone = zone(state, hosting, domain_id).await?;
    let keys = store::of_zone(&state.db, zone.id).await.map_err(internal)?;
    let parent = parent_ds(state, &zone.name, &keys).await;
    Ok(Json(DnssecView {
        zone: zone.name,
        enabled: !keys.is_empty(),
        allowed,
        keys: keys.into_iter().map(view).collect(),
        parent_ds: parent.to_owned(),
    }))
}

/// Has the server make keys for a zone and keeps them. Returns what was kept.
async fn make_keys(
    state: &DomainsState,
    dns: &dyn DnsProvider,
    zone: &Zone,
    types: &[KeyType],
    algorithm: Algorithm,
    active: bool,
) -> Result<Vec<Key>, AppError> {
    let mut kept = Vec::new();
    for key_type in types {
        let (made, private) = dns
            .add_key(
                &zone.name,
                &NewKey {
                    key_type: *key_type,
                    algorithm,
                    active,
                    private_key: None,
                },
            )
            .await
            .map_err(|e| server_error(&e))?;
        let sealed = state
            .master_key
            .seal(
                &store::key_context(zone.id, &made.dnskey),
                private.expose_secret().as_bytes(),
            )
            .map_err(internal)?;
        let mut conn = state.db.acquire().await.map_err(internal)?;
        kept.push(
            store::insert(
                &mut conn,
                &store::NewKey {
                    zone_id: zone.id,
                    key_type: made.key_type.as_str(),
                    algorithm: made.algorithm.as_str(),
                    active: made.active,
                    key_tag: made.key_tag,
                    dnskey: &made.dnskey,
                    ds: &made.ds,
                    private_key_enc: &sealed,
                },
            )
            .await
            .map_err(internal)?,
        );
    }
    Ok(kept)
}

fn parse_add(req: &AddDnssecKey) -> Result<(Vec<KeyType>, Algorithm, bool), AppError> {
    let mut errors = Vec::new();
    let types = match req.key_type.as_deref() {
        None | Some("csk") => vec![KeyType::Csk],
        Some("ksk_zsk") => vec![KeyType::Ksk, KeyType::Zsk],
        Some("ksk") => vec![KeyType::Ksk],
        Some("zsk") => vec![KeyType::Zsk],
        Some(_) => {
            errors.push(FieldError::new(
                "key_type",
                "invalid",
                "One of csk, ksk_zsk, ksk, zsk.",
            ));
            Vec::new()
        }
    };
    let algorithm = match req.algorithm.as_deref() {
        None => Algorithm::EcdsaP256Sha256,
        Some(a) => Algorithm::parse(a).unwrap_or_else(|| {
            errors.push(FieldError::new(
                "algorithm",
                "invalid",
                "One of ECDSAP256SHA256, ECDSAP384SHA384, RSASHA256, RSASHA512.",
            ));
            Algorithm::EcdsaP256Sha256
        }),
    };
    if errors.is_empty() {
        Ok((types, algorithm, req.active.unwrap_or(true)))
    } else {
        Err(AppError::validation(errors))
    }
}

async fn audit(
    state: &DomainsState,
    who: &Principal,
    hosting: &Hosting,
    action: &'static str,
    zone: &Zone,
    metadata: serde_json::Value,
) -> Result<(), AppError> {
    let mut conn = state.db.acquire().await.map_err(internal)?;
    builtpanel_audit::insert(
        &mut *conn,
        &AuditEntry::new(action, Outcome::Success)
            .actor(who.account_id())
            .tenant(hosting.tenant.id)
            .target("dns_zone", zone.id)
            .metadata(metadata),
    )
    .await
    .map_err(internal)?;
    Ok(())
}

async fn add(
    state: &DomainsState,
    who: &Principal,
    hosting: &Hosting,
    domain_id: Uuid,
    req: &AddDnssecKey,
) -> Result<(StatusCode, Json<DnssecView>), AppError> {
    let (types, algorithm, active) = parse_add(req)?;
    let dns = provider(state)?;
    let zone = zone(state, hosting, domain_id).await?;
    on_server(&zone)?;
    let made = make_keys(state, dns.as_ref(), &zone, &types, algorithm, active).await?;
    audit(
        state,
        who,
        hosting,
        "dns.dnssec_key_created",
        &zone,
        serde_json::json!({
            "zone": zone.name,
            "keys": made.iter().map(|k| format!("{} {} {}", k.key_type, k.algorithm, k.key_tag)).collect::<Vec<_>>(),
            "active": active,
        }),
    )
    .await?;
    let Json(v) = read(state, hosting, domain_id, true).await?;
    Ok((StatusCode::CREATED, Json(v)))
}

/// The server's id of a key the panel keeps, found by its DNSKEY.
async fn server_id(dns: &dyn DnsProvider, zone: &str, key: &Key) -> Result<Option<u64>, AppError> {
    Ok(dns
        .list_keys(zone)
        .await
        .map_err(|e| server_error(&e))?
        .into_iter()
        .find(|k| k.dnskey == key.dnskey)
        .map(|k| k.id))
}

async fn disable(
    state: &DomainsState,
    who: &Principal,
    hosting: &Hosting,
    domain_id: Uuid,
) -> Result<Json<DnssecDisabled>, AppError> {
    let dns = provider(state)?;
    let zone = zone(state, hosting, domain_id).await?;
    let keys = store::of_zone(&state.db, zone.id).await.map_err(internal)?;
    // Every key the server has for the zone goes, also ones made there by hand.
    for key in dns
        .list_keys(&zone.name)
        .await
        .map_err(|e| server_error(&e))?
    {
        dns.delete_key(&zone.name, key.id)
            .await
            .map_err(|e| server_error(&e))?;
    }
    let parent_remains = matches!(
        parent_ds(state, &zone.name, &keys).await,
        "present" | "other"
    );
    let mut tx = state.db.begin().await.map_err(internal)?;
    let removed = store::delete(&mut tx, &keys.iter().map(|k| k.id).collect::<Vec<_>>())
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    audit(
        state,
        who,
        hosting,
        "dns.dnssec_disabled",
        &zone,
        serde_json::json!({ "zone": zone.name, "removed": removed, "parent_ds_remains": parent_remains }),
    )
    .await?;
    Ok(Json(DnssecDisabled {
        removed,
        parent_ds_remains: parent_remains,
    }))
}

async fn key_of(state: &DomainsState, zone: &Zone, key_id: Uuid) -> Result<Key, AppError> {
    store::of_zone(&state.db, zone.id)
        .await
        .map_err(internal)?
        .into_iter()
        .find(|k| k.id == key_id)
        .ok_or_else(|| AppError::not_found("key"))
}

async fn set_key(
    state: &DomainsState,
    who: &Principal,
    hosting: &Hosting,
    domain_id: Uuid,
    key_id: Uuid,
    active: bool,
) -> Result<Json<DnssecView>, AppError> {
    let dns = provider(state)?;
    let zone = zone(state, hosting, domain_id).await?;
    let key = key_of(state, &zone, key_id).await?;
    let id = server_id(dns.as_ref(), &zone.name, &key)
        .await?
        .ok_or_else(|| {
            AppError::conflict(
                "key_not_on_server",
                "The DNS server does not have this key.",
            )
        })?;
    dns.set_key_active(&zone.name, id, active)
        .await
        .map_err(|e| server_error(&e))?;
    let mut conn = state.db.acquire().await.map_err(internal)?;
    store::set_active(&mut conn, key.id, active)
        .await
        .map_err(internal)?;
    drop(conn);
    audit(
        state,
        who,
        hosting,
        "dns.dnssec_key_changed",
        &zone,
        serde_json::json!({ "zone": zone.name, "key_tag": key.key_tag, "active": active }),
    )
    .await?;
    read(state, hosting, domain_id, true).await
}

async fn delete_key(
    state: &DomainsState,
    who: &Principal,
    hosting: &Hosting,
    domain_id: Uuid,
    key_id: Uuid,
) -> Result<Json<DnssecView>, AppError> {
    let dns = provider(state)?;
    let zone = zone(state, hosting, domain_id).await?;
    let key = key_of(state, &zone, key_id).await?;
    if let Some(id) = server_id(dns.as_ref(), &zone.name, &key).await? {
        dns.delete_key(&zone.name, id)
            .await
            .map_err(|e| server_error(&e))?;
    }
    let mut conn = state.db.acquire().await.map_err(internal)?;
    store::delete(&mut conn, &[key.id])
        .await
        .map_err(internal)?;
    drop(conn);
    audit(
        state,
        who,
        hosting,
        "dns.dnssec_key_deleted",
        &zone,
        serde_json::json!({ "zone": zone.name, "key_tag": key.key_tag, "key_type": key.key_type }),
    )
    .await?;
    read(state, hosting, domain_id, true).await
}

// ------------------------------------------------------------------- handlers

/// A domain's DNSSEC.
#[utoipa::path(
    get,
    path = "/api/v1/admin/domains/{id}/dns/dnssec",
    tag = "domains",
    operation_id = "adminGetDnssec",
    security(("session" = [])),
    params(("id" = Uuid, Path, description = "Domain id")),
    responses(
        (status = 200, description = "Its keys and what the parent zone holds", body = DnssecView),
        (status = 403, description = "`permission_denied`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`no_zone`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_get(
    State(state): State<DomainsState>,
    _who: Require<DomainsRead>,
    Path(id): Path<Uuid>,
) -> Result<Json<DnssecView>, AppError> {
    let h = tenant_of_domain(&state, id).await?;
    read(&state, &h, id, true).await
}

/// Make a DNSSEC key (or a pair) for a domain's zone.
#[utoipa::path(
    post,
    path = "/api/v1/admin/domains/{id}/dns/dnssec",
    tag = "domains",
    operation_id = "adminAddDnssecKey",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Domain id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = AddDnssecKey,
    responses(
        (status = 201, description = "Made; the zone is signed with it if active", body = DnssecView),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`no_zone`, `zone_not_on_server`, `dns_not_configured` or `dns_refused`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "An unknown key type or algorithm", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_add(
    State(state): State<DomainsState>,
    Require(who, _): Require<DomainsManage>,
    Path(id): Path<Uuid>,
    Json(req): Json<AddDnssecKey>,
) -> Result<(StatusCode, Json<DnssecView>), AppError> {
    let h = tenant_of_domain(&state, id).await?;
    add(&state, &who, &h, id, &req).await
}

/// Turn DNSSEC off for a domain's zone (removes every key).
#[utoipa::path(
    delete,
    path = "/api/v1/admin/domains/{id}/dns/dnssec",
    tag = "domains",
    operation_id = "adminDisableDnssec",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Domain id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 200, description = "Off; says whether the parent still holds a DS", body = DnssecDisabled),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`no_zone`, `dns_not_configured` or `dns_refused`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_disable(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Path(id): Path<Uuid>,
) -> Result<Json<DnssecDisabled>, AppError> {
    let h = tenant_of_domain(&state, id).await?;
    disable(&state, &who, &h, id).await
}

/// Turn one DNSSEC key on or off.
#[utoipa::path(
    patch,
    path = "/api/v1/admin/domains/{id}/dns/dnssec/keys/{key_id}",
    tag = "domains",
    operation_id = "adminSetDnssecKey",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Domain id"),
        ("key_id" = Uuid, Path, description = "Key id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = SetDnssecKey,
    responses(
        (status = 200, description = "Changed", body = DnssecView),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain or key", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`key_not_on_server`, `dns_not_configured` or `dns_refused`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_set_key(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Path((id, key_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<SetDnssecKey>,
) -> Result<Json<DnssecView>, AppError> {
    let h = tenant_of_domain(&state, id).await?;
    set_key(&state, &who, &h, id, key_id, req.active).await
}

/// Remove one DNSSEC key.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/domains/{id}/dns/dnssec/keys/{key_id}",
    tag = "domains",
    operation_id = "adminDeleteDnssecKey",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Domain id"),
        ("key_id" = Uuid, Path, description = "Key id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 200, description = "Removed", body = DnssecView),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain or key", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`dns_not_configured` or `dns_refused`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_delete_key(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Path((id, key_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<DnssecView>, AppError> {
    let h = tenant_of_domain(&state, id).await?;
    delete_key(&state, &who, &h, id, key_id).await
}

/// Sign many zones with a CSK each.
#[utoipa::path(
    post,
    path = "/api/v1/admin/dns/dnssec",
    tag = "domains",
    operation_id = "adminBulkDnssec",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = BulkDnssec,
    responses(
        (status = 200, description = "Signed, and what was left out", body = BulkDnssecDone),
        (status = 403, description = "`permission_denied`, `reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`dns_not_configured`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "No zones or more than 500, an unknown algorithm", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_bulk(
    State(state): State<DomainsState>,
    RequireRecent(who, _): RequireRecent<DomainsManage>,
    Json(req): Json<BulkDnssec>,
) -> Result<Json<BulkDnssecDone>, AppError> {
    check_zone_ids(&req.zone_ids)?;
    let (_, algorithm, _) = parse_add(&AddDnssecKey {
        algorithm: req.algorithm.clone(),
        ..AddDnssecKey::default()
    })?;
    let dns = provider(&state)?;
    let mut signed = Vec::new();
    let mut skipped = Vec::new();
    for zone_id in &req.zone_ids {
        let skip = |reason: &str| BulkSkipped {
            zone_id: *zone_id,
            reason: reason.to_owned(),
        };
        let Some(zone) = zones::zone(&state.db, *zone_id).await.map_err(internal)? else {
            skipped.push(skip("not_found"));
            continue;
        };
        if zone.status != "active" {
            skipped.push(skip("not_on_server"));
            continue;
        }
        if !store::of_zone(&state.db, zone.id)
            .await
            .map_err(internal)?
            .is_empty()
        {
            skipped.push(skip("signed_already"));
            continue;
        }
        match make_keys(
            &state,
            dns.as_ref(),
            &zone,
            &[KeyType::Csk],
            algorithm,
            true,
        )
        .await
        {
            Ok(_) => signed.push(zone.name),
            Err(e) => skipped.push(skip(&e.to_string())),
        }
    }
    let mut conn = state.db.acquire().await.map_err(internal)?;
    builtpanel_audit::insert(
        &mut *conn,
        &AuditEntry::new("dns.dnssec_bulk_signed", Outcome::Success)
            .actor(who.account_id())
            .metadata(serde_json::json!({
                "algorithm": algorithm.as_str(),
                "signed": signed,
                "skipped": skipped.len(),
            })),
    )
    .await
    .map_err(internal)?;
    Ok(Json(BulkDnssecDone { signed, skipped }))
}

/// Your domain's DNSSEC.
#[utoipa::path(
    get,
    path = "/api/v1/client/domains/{id}/dns/dnssec",
    tag = "domains",
    operation_id = "clientGetDnssec",
    security(("session" = [])),
    params(("id" = Uuid, Path, description = "Domain id")),
    responses(
        (status = 200, description = "Its keys, what the parent zone holds, and whether the plan allows changes", body = DnssecView),
        (status = 403, description = "`client_only`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain (or it is not yours)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`no_zone`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn client_get(
    State(state): State<DomainsState>,
    who: Principal,
    Path(id): Path<Uuid>,
) -> Result<Json<DnssecView>, AppError> {
    let h = client_hosting(&state, &who).await?;
    let allowed = require_feature(&state, &h).await.is_ok();
    read(&state, &h, id, allowed).await
}

/// Make a DNSSEC key (or a pair) for your domain's zone.
#[utoipa::path(
    post,
    path = "/api/v1/client/domains/{id}/dns/dnssec",
    tag = "domains",
    operation_id = "clientAddDnssecKey",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Domain id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = AddDnssecKey,
    responses(
        (status = 201, description = "Made", body = DnssecView),
        (status = 403, description = "`client_only`, `csrf_failed` or `feature_disabled`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain (or it is not yours)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`no_zone`, `zone_not_on_server`, `dns_not_configured` or `dns_refused`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "An unknown key type or algorithm", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn client_add(
    State(state): State<DomainsState>,
    who: Principal,
    Path(id): Path<Uuid>,
    Json(req): Json<AddDnssecKey>,
) -> Result<(StatusCode, Json<DnssecView>), AppError> {
    let h = client_hosting(&state, &who).await?;
    require_feature(&state, &h).await?;
    add(&state, &who, &h, id, &req).await
}

/// Turn DNSSEC off for your domain's zone.
#[utoipa::path(
    delete,
    path = "/api/v1/client/domains/{id}/dns/dnssec",
    tag = "domains",
    operation_id = "clientDisableDnssec",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Domain id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 200, description = "Off", body = DnssecDisabled),
        (status = 403, description = "`client_only`, `csrf_failed` or `feature_disabled`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain (or it is not yours)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`no_zone`, `dns_not_configured` or `dns_refused`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn client_disable(
    State(state): State<DomainsState>,
    who: Principal,
    Path(id): Path<Uuid>,
) -> Result<Json<DnssecDisabled>, AppError> {
    let h = client_hosting(&state, &who).await?;
    require_feature(&state, &h).await?;
    disable(&state, &who, &h, id).await
}

/// Turn one of your zone's DNSSEC keys on or off.
#[utoipa::path(
    patch,
    path = "/api/v1/client/domains/{id}/dns/dnssec/keys/{key_id}",
    tag = "domains",
    operation_id = "clientSetDnssecKey",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Domain id"),
        ("key_id" = Uuid, Path, description = "Key id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = SetDnssecKey,
    responses(
        (status = 200, description = "Changed", body = DnssecView),
        (status = 403, description = "`client_only`, `csrf_failed` or `feature_disabled`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain or key", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`key_not_on_server`, `dns_not_configured` or `dns_refused`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn client_set_key(
    State(state): State<DomainsState>,
    who: Principal,
    Path((id, key_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<SetDnssecKey>,
) -> Result<Json<DnssecView>, AppError> {
    let h = client_hosting(&state, &who).await?;
    require_feature(&state, &h).await?;
    set_key(&state, &who, &h, id, key_id, req.active).await
}

/// Remove one of your zone's DNSSEC keys.
#[utoipa::path(
    delete,
    path = "/api/v1/client/domains/{id}/dns/dnssec/keys/{key_id}",
    tag = "domains",
    operation_id = "clientDeleteDnssecKey",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Domain id"),
        ("key_id" = Uuid, Path, description = "Key id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 200, description = "Removed", body = DnssecView),
        (status = 403, description = "`client_only`, `csrf_failed` or `feature_disabled`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such domain or key", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`dns_not_configured` or `dns_refused`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`dns_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn client_delete_key(
    State(state): State<DomainsState>,
    who: Principal,
    Path((id, key_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<DnssecView>, AppError> {
    let h = client_hosting(&state, &who).await?;
    require_feature(&state, &h).await?;
    delete_key(&state, &who, &h, id, key_id).await
}
