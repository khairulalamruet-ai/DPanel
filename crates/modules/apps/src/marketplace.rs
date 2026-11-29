//! The software marketplace (server software in a customer's account: databases, message queues,
//! Java tools, ...), on top of the containers of [`crate::containers`].
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/client/marketplace` | the owner; the `runtime_apps` feature |
//! | POST | `/api/v1/client/marketplace/{slug}/install` | the same |
//! | POST | `/api/v1/client/marketplace/{slug}/update` | the same |
//! | DELETE | `/api/v1/client/marketplace/{slug}` | the same |
//! | GET | `/api/v1/admin/marketplace` | `admin.apps.read` |
//! | POST, DELETE | `/api/v1/admin/marketplace/{slug}` | `admin.apps.manage` |
//!
//! An administrator decides what customers may install, as on the server panels customers know:
//! *install* (here) approves a software's image and makes it a feature of plans (`app_<slug>`),
//! so a customer gets it when the feature set of their plan includes it; *remove* uninstalls it:
//! it is not offered and not a feature any more (what customers run keeps running).
//!
//! The list is the marketplace of the build (`deploy/marketplace/`) with, for each software, what
//! this account has installed and whether a newer version is on offer. Installing adds the
//! entry's image (pinned by digest, marked `marketplace:<slug>:<version>` in its note) to the
//! image catalog when it is not there and runs it as a container with the entry's port, memory
//! and environment, so every limit and every check of a client container applies as it is. An
//! administrator who disables the image stops new installs of it. An update runs the container
//! again from the newer image with the same /data folder (what a software keeps anywhere else in
//! its own file system is new after an update, as with any container); uninstalling removes the
//! container.

use std::collections::BTreeSet;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_catalog::marketplace::{self, Kind, Software};
use builtpanel_database::{
    container_images::{self as images, Image},
    marketplace_features as app_features, plans, runtime_apps as store,
};
use builtpanel_http_kit::{AppError, ProblemDetails};
use builtpanel_rbac::{Principal, Require};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use builtpanel_rbac::permissions::{AppsManage, AppsRead};

use super::{AppsState, containers, internal, runtime};

/// The routes.
pub fn client_router() -> Router<AppsState> {
    Router::new()
        .route("/api/v1/client/marketplace", get(list))
        .route("/api/v1/client/marketplace/{slug}/install", post(install))
        .route("/api/v1/client/marketplace/{slug}/update", post(update))
        .route("/api/v1/client/marketplace/{slug}", delete(uninstall))
}

/// The routes without a session: the logos (an `<img>` loads them; they are the same for everyone).
pub fn public_router() -> Router<AppsState> {
    Router::new().route("/api/v1/public/marketplace/logos/{slug}", get(logo))
}

/// Where an entry's logo is served, when it has one.
fn logo_url(slug: &str) -> Option<String> {
    marketplace::logo(slug).map(|_| format!("/api/v1/public/marketplace/logos/{slug}"))
}

/// The logo of a piece of software.
#[utoipa::path(get, path = "/api/v1/public/marketplace/logos/{slug}", tag = "apps",
    operation_id = "marketplaceLogo",
    params(("slug" = String, Path, description = "Software")),
    responses((status = 200, description = "The image (GIF, PNG, JPEG or SVG)", content_type = "image/*"),
              (status = 404, description = "No logo", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn logo(Path(slug): Path<String>) -> Result<Response, AppError> {
    let (kind, bytes) = marketplace::logo(&slug).ok_or_else(|| AppError::not_found("logo"))?;
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    // A build carries one set of logos; a day is long enough and short enough.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // An SVG opened on its own is a document: nothing in it may run or load.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
    );
    Ok(response)
}

/// The administrator's routes.
pub fn admin_router() -> Router<AppsState> {
    Router::new()
        .route("/api/v1/admin/marketplace", get(admin_list))
        .route(
            "/api/v1/admin/marketplace/{slug}",
            post(admin_install).delete(admin_remove),
        )
        .route(
            "/api/v1/admin/marketplace/{slug}/feature",
            post(admin_add_feature).delete(admin_remove_feature),
        )
}

/// What this account has of a software.
#[derive(Debug, Serialize, ToSchema)]
pub struct Installed {
    /// The container's id.
    pub id: Uuid,
    /// The version it runs.
    pub version: String,
    /// `pending`, `ready`, `failed` or `removing`.
    pub status: String,
    /// Why it failed.
    pub error: Option<String>,
    /// A newer version is on offer.
    pub update_available: bool,
}

/// One piece of software of the marketplace.
#[derive(Debug, Serialize, ToSchema)]
pub struct SoftwareView {
    /// Identifier.
    pub slug: String,
    /// Name.
    pub name: String,
    /// The group (`databases`, `web_servers`, ...).
    pub category: String,
    /// The group's name.
    pub category_name: String,
    /// What it is.
    pub description: String,
    /// SPDX license.
    pub license: String,
    /// Project page.
    pub homepage: String,
    /// `container` (install here), `builtin` (the panel has it) or `unavailable`.
    pub kind: String,
    /// The version on offer.
    pub version: String,
    /// The Webuzo names this entry stands for.
    pub covers: Vec<String>,
    /// `builtin`: where in the panel.
    pub provided_by: String,
    /// `unavailable`: why.
    pub reason: String,
    /// `container`: how to reach it from the account's other applications.
    pub usage: String,
    /// `container`: the port inside the account's network.
    pub port: i32,
    /// `container`: the memory it gets, MiB.
    pub memory_mb: i32,
    /// Where its logo is (none: show the initials of the name).
    pub logo_url: Option<String>,
    /// What the account has.
    pub installed: Option<Installed>,
}

/// The account's installed software: container id, slug, version, status, error.
struct Have {
    id: Uuid,
    slug: String,
    version: String,
    status: String,
    error: Option<String>,
}

fn parse_note(note: &str) -> Option<(String, String)> {
    let rest = note.strip_prefix("marketplace:")?;
    let (slug, version) = rest.split_once(':')?;
    Some((slug.to_owned(), version.to_owned()))
}

async fn installed_of(state: &AppsState, tenant_id: Uuid) -> Result<Vec<Have>, AppError> {
    let rows: Vec<_> = store::list(&state.db, tenant_id)
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|r| r.kind == "container")
        .collect();
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let links = images::of_apps(&state.db, &ids).await.map_err(internal)?;
    let all = images::list(&state.db, false).await.map_err(internal)?;
    let mut have = Vec::new();
    for row in rows {
        let Some((_, image_id)) = links.iter().find(|(app, _)| *app == row.id) else {
            continue;
        };
        let Some((slug, version)) = all
            .iter()
            .find(|i| i.id == *image_id)
            .and_then(|i| parse_note(&i.note))
        else {
            continue;
        };
        have.push(Have {
            id: row.id,
            slug,
            version,
            status: row.status.clone(),
            error: row.error.clone(),
        });
    }
    Ok(have)
}

/// How many customer installations each marketplace entry has, across all accounts.
async fn installs_by_slug(
    state: &AppsState,
) -> Result<std::collections::BTreeMap<String, i64>, AppError> {
    let rows = images::installs_by_note(&state.db, "marketplace:")
        .await
        .map_err(internal)?;
    let mut out = std::collections::BTreeMap::new();
    for (note, n) in rows {
        if let Some((slug, _)) = parse_note(&note) {
            *out.entry(slug).or_insert(0) += n;
        }
    }
    Ok(out)
}

/// The references of the images the administrator offers (enabled).
async fn offered_references(
    state: &AppsState,
) -> Result<std::collections::BTreeSet<String>, AppError> {
    Ok(images::list(&state.db, true)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|i| i.reference)
        .collect())
}

fn catalog() -> Result<Vec<Software>, AppError> {
    marketplace::embedded().map_err(internal)
}

fn find(slug: &str) -> Result<Software, AppError> {
    catalog()?
        .into_iter()
        .find(|s| s.slug == slug)
        .ok_or_else(|| AppError::not_found("software"))
}

fn category_name(key: &str) -> String {
    marketplace::CATEGORIES
        .iter()
        .find(|(k, _)| *k == key)
        .map_or_else(|| key.to_owned(), |(_, n)| (*n).to_owned())
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Container => "container",
        Kind::Builtin => "builtin",
        Kind::Unavailable => "unavailable",
    }
}

/// The marketplace, with what this account has installed.
#[utoipa::path(get, path = "/api/v1/client/marketplace", tag = "apps",
    operation_id = "clientListMarketplace", security(("session" = [])),
    responses((status = 200, description = "The software, grouped by category order", body = Vec<SoftwareView>),
              (status = 403, description = "`client_only` or `feature_disabled`", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn list(
    State(state): State<AppsState>,
    who: Principal,
) -> Result<Json<Vec<SoftwareView>>, AppError> {
    let (tenant, plan) = runtime::feature(&state, &who).await?;
    let have = installed_of(&state, tenant.id).await?;
    let offered = offered_references(&state).await?;
    // Software made into a feature that this plan does not include is not shown (unless it is
    // installed already: it can still be removed).
    let barred = barred(&state, plan.id, &app_features(&state).await?).await?;
    Ok(Json(
        catalog()?
            .into_iter()
            .filter(|s| {
                let installed = have
                    .iter()
                    .any(|h| h.slug == s.slug && h.status != "removing");
                installed
                    || (!barred.contains(&s.slug)
                        && (s.kind != Kind::Container || offered.contains(&s.reference())))
            })
            .map(|s| {
                let installed = have
                    .iter()
                    .find(|h| h.slug == s.slug && h.status != "removing")
                    .map(|h| Installed {
                        id: h.id,
                        version: h.version.clone(),
                        status: h.status.clone(),
                        error: h.error.clone(),
                        update_available: h.version != s.version,
                    });
                SoftwareView {
                    logo_url: logo_url(&s.slug),
                    category_name: category_name(&s.category),
                    kind: kind_name(s.kind).to_owned(),
                    slug: s.slug,
                    name: s.name,
                    category: s.category,
                    description: s.description,
                    license: s.license,
                    homepage: s.homepage,
                    version: s.version,
                    covers: s.covers,
                    provided_by: s.provided_by,
                    reason: s.reason,
                    usage: s.usage,
                    port: s.port,
                    memory_mb: s.memory_mb,
                    installed,
                }
            })
            .collect(),
    ))
}

/// The image of this entry in the image catalog (added when it is not there).
async fn image_of(state: &AppsState, s: &Software) -> Result<Image, AppError> {
    let image = add_image(state, s).await?;
    // How it is run follows the entry (a build may change it for the same image).
    let run = images::RunAs {
        user: &s.user,
        data_path: if s.data.is_empty() { "/data" } else { &s.data },
    };
    if image.run_as != run.user || image.data_path != run.data_path {
        images::set_run_as(&state.db, image.id, run)
            .await
            .map_err(internal)?;
    }
    Ok(image)
}

/// The image of this entry in the image catalog, added when it is not there.
async fn add_image(state: &AppsState, s: &Software) -> Result<Image, AppError> {
    let reference = s.reference();
    if let Some(i) = images::list(&state.db, false)
        .await
        .map_err(internal)?
        .into_iter()
        .find(|i| i.reference == reference)
    {
        return Ok(i);
    }
    let name = image_name(s);
    let note = s.image_note();
    let write = images::Write {
        name: &name,
        reference: &reference,
        default_port: s.port,
        default_memory_mb: s.memory_mb,
        note: &note,
        enabled: true,
    };
    match images::insert(&state.db, &write).await {
        Ok(i) => Ok(i),
        // Added by a request at the same moment.
        Err(images::WriteError::Taken) => images::list(&state.db, false)
            .await
            .map_err(internal)?
            .into_iter()
            .find(|i| i.reference == reference)
            .ok_or_else(|| internal(std::io::Error::other("the image could not be added"))),
        Err(images::WriteError::Database(e)) => Err(internal(e)),
    }
}

/// The catalog name of an entry's image: what the catalog accepts (letters, digits, `.`, `_`, `-`).
fn image_name(s: &Software) -> String {
    let text: String = format!("marketplace-{}-{}", s.slug, s.version)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    text.chars().take(61).collect()
}

fn installable(s: &Software) -> Result<(), AppError> {
    match s.kind {
        Kind::Container => Ok(()),
        Kind::Builtin => Err(AppError::conflict(
            "builtin",
            format!("{} is part of the panel: {}.", s.name, s.provided_by),
        )),
        Kind::Unavailable => Err(AppError::conflict(
            "unavailable",
            format!("{} cannot be installed here: {}", s.name, s.reason),
        )),
    }
}

/// What to give for a new installation.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallRequest {
    /// The domain that shows it (software that has a web page of its own).
    pub domain_id: Option<Uuid>,
}

/// Install a piece of software.
#[utoipa::path(post, path = "/api/v1/client/marketplace/{slug}/install", tag = "apps",
    operation_id = "clientInstallSoftware", security(("session" = [])),
    params(("slug" = String, Path, description = "Software"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = InstallRequest,
    responses((status = 202, description = "Queued", body = containers::ContainerView),
              (status = 404, description = "No such software", body = ProblemDetails, content_type = "application/problem+json"),
              (status = 403, description = "`feature_disabled`: the plan does not include this software", body = ProblemDetails, content_type = "application/problem+json"),
              (status = 409, description = "`already_installed`, `builtin`, `unavailable`, `limit_reached` or `tenant_not_running`", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn install(
    State(state): State<AppsState>,
    who: Principal,
    Path(slug): Path<String>,
    body: Option<Json<InstallRequest>>,
) -> Result<(StatusCode, Json<containers::ContainerView>), AppError> {
    let s = find(&slug)?;
    installable(&s)?;
    let (tenant, plan) = runtime::feature(&state, &who).await?;
    let made_feature = BTreeSet::from([s.slug.clone()]);
    if app_features(&state).await?.contains(&s.slug)
        && !barred(&state, plan.id, &made_feature).await?.is_empty()
    {
        return Err(AppError::forbidden(
            "feature_disabled",
            format!("{} is not included in this plan.", s.name),
        ));
    }
    if !offered_references(&state).await?.contains(&s.reference()) {
        return Err(AppError::conflict(
            "not_offered",
            format!("{} is not offered on this server.", s.name),
        ));
    }
    if installed_of(&state, tenant.id)
        .await?
        .iter()
        .any(|h| h.slug == s.slug && h.status != "removing")
    {
        return Err(AppError::conflict(
            "already_installed",
            format!("{} is installed already.", s.name),
        ));
    }
    let image = image_of(&state, &s).await?;
    let request = containers::CreateContainer {
        name: s.slug.clone(),
        image_id: image.id,
        port: Some(s.port),
        memory_mb: Some(s.memory_mb),
        env: Some(s.env.clone()),
        domain_id: body.and_then(|Json(b)| b.domain_id),
    };
    containers::client_create(State(state), who, Json(request)).await
}

/// Run an installed software again from the version on offer.
#[utoipa::path(post, path = "/api/v1/client/marketplace/{slug}/update", tag = "apps",
    operation_id = "clientUpdateSoftware", security(("session" = [])),
    params(("slug" = String, Path, description = "Software"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses((status = 202, description = "Queued", body = containers::ContainerView),
              (status = 404, description = "No such software, or it is not installed", body = ProblemDetails, content_type = "application/problem+json"),
              (status = 409, description = "`up_to_date`, `limit_reached` or `tenant_not_running`", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn update(
    State(state): State<AppsState>,
    who: Principal,
    Path(slug): Path<String>,
) -> Result<(StatusCode, Json<containers::ContainerView>), AppError> {
    let s = find(&slug)?;
    installable(&s)?;
    let (tenant, _) = runtime::feature(&state, &who).await?;
    let have = installed_of(&state, tenant.id)
        .await?
        .into_iter()
        .find(|h| h.slug == s.slug && h.status != "removing")
        .ok_or_else(|| AppError::not_found("installation"))?;
    if have.version == s.version {
        return Err(AppError::conflict(
            "up_to_date",
            format!("{} is at {} already.", s.name, s.version),
        ));
    }
    let image = image_of(&state, &s).await?;
    let request = containers::ChangeContainer {
        image_id: Some(image.id),
        port: Some(s.port),
        memory_mb: None,
        env: Some(s.env.clone()),
        domain_id: None,
    };
    containers::client_update(State(state), who, Path(have.id), Json(request)).await
}

/// Remove an installed software (its container goes).
#[utoipa::path(delete, path = "/api/v1/client/marketplace/{slug}", tag = "apps",
    operation_id = "clientUninstallSoftware", security(("session" = [])),
    params(("slug" = String, Path, description = "Software"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses((status = 202, description = "Queued"),
              (status = 404, description = "No such software, or it is not installed", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn uninstall(
    State(state): State<AppsState>,
    who: Principal,
    Path(slug): Path<String>,
) -> Result<StatusCode, AppError> {
    let s = find(&slug)?;
    let (tenant, _) = runtime::feature(&state, &who).await?;
    let have = installed_of(&state, tenant.id)
        .await?
        .into_iter()
        .find(|h| h.slug == s.slug && h.status != "removing")
        .ok_or_else(|| AppError::not_found("installation"))?;
    runtime::remove(State(state), who, Path(have.id)).await
}

/// One piece of software as an administrator sees it.
#[derive(Debug, Serialize, ToSchema)]
pub struct AdminSoftwareView {
    /// Identifier.
    pub slug: String,
    /// Name.
    pub name: String,
    /// The group (`databases`, `web_servers`, ...).
    pub category: String,
    /// The group's name.
    pub category_name: String,
    /// What it is.
    pub description: String,
    /// SPDX license.
    pub license: String,
    /// Project page.
    pub homepage: String,
    /// `container` (can be offered), `builtin` (the panel has it) or `unavailable`.
    pub kind: String,
    /// The version this build installs.
    pub version: String,
    /// `builtin`: where in the panel.
    pub provided_by: String,
    /// `unavailable`: why.
    pub reason: String,
    /// `container`: the memory it gets, MiB.
    pub memory_mb: i32,
    /// Where its logo is (none: show the initials of the name).
    pub logo_url: Option<String>,
    /// When the administrator made it a feature: its key (`app_<slug>`). Customers then see it
    /// only when the feature set of their plan includes that key.
    pub feature_key: Option<String>,
    /// Customers may install it.
    pub offered: bool,
    /// How many customer installations of it there are (any version, not being removed).
    pub installs: i64,
}

/// The whole marketplace, with what is offered to customers.
#[utoipa::path(get, path = "/api/v1/admin/marketplace", tag = "apps",
    operation_id = "adminListMarketplace", security(("session" = [])),
    responses((status = 200, description = "The software", body = Vec<AdminSoftwareView>),
              (status = 403, description = "`permission_denied`", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn admin_list(
    State(state): State<AppsState>,
    _who: Require<AppsRead>,
) -> Result<Json<Vec<AdminSoftwareView>>, AppError> {
    let offered = offered_references(&state).await?;
    let features = app_features(&state).await?;
    let installs = installs_by_slug(&state).await?;
    Ok(Json(
        catalog()?
            .into_iter()
            .map(|s| AdminSoftwareView {
                installs: installs.get(&s.slug).copied().unwrap_or(0),
                feature_key: features
                    .contains(&s.slug)
                    .then(|| app_features::key(&s.slug)),
                logo_url: logo_url(&s.slug),
                offered: s.kind == Kind::Container && offered.contains(&s.reference()),
                category_name: category_name(&s.category),
                kind: kind_name(s.kind).to_owned(),
                slug: s.slug,
                name: s.name,
                category: s.category,
                description: s.description,
                license: s.license,
                homepage: s.homepage,
                version: s.version,
                provided_by: s.provided_by,
                reason: s.reason,
                memory_mb: s.memory_mb,
            })
            .collect(),
    ))
}

/// Install a piece of software on the server: its image is approved and it becomes a feature of
/// plans (`app_<slug>`); customers whose plan includes that feature can then install it.
#[utoipa::path(post, path = "/api/v1/admin/marketplace/{slug}", tag = "apps",
    operation_id = "adminInstallSoftware", security(("session" = [])),
    params(("slug" = String, Path, description = "Software"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses((status = 204, description = "Installed, and a feature of plans"),
              (status = 404, description = "No such software", body = ProblemDetails, content_type = "application/problem+json"),
              (status = 409, description = "`builtin` or `unavailable`", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn admin_install(
    State(state): State<AppsState>,
    Require(who, _): Require<AppsManage>,
    Path(slug): Path<String>,
) -> Result<StatusCode, AppError> {
    let s = find(&slug)?;
    installable(&s)?;
    let image = image_of(&state, &s).await?;
    if !image.enabled {
        images::update(
            &state.db,
            image.id,
            &images::Write {
                name: &image.name,
                reference: "",
                default_port: image.default_port,
                default_memory_mb: image.default_memory_mb,
                note: &image.note,
                enabled: true,
            },
        )
        .await
        .map_err(|e| match e {
            images::WriteError::Taken => internal(std::io::Error::other("image name taken")),
            images::WriteError::Database(db) => internal(db),
        })?;
    }
    app_features::add(&state.db, &s.slug, &s.name)
        .await
        .map_err(internal)?;
    builtpanel_audit::insert(
        &state.db,
        &containers::audit("marketplace.offered", &who, image.id),
    )
    .await
    .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The slugs of the software the administrator made into features.
async fn app_features(state: &AppsState) -> Result<BTreeSet<String>, AppError> {
    Ok(app_features::list(&state.db)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|a| a.slug)
        .collect())
}

/// The slugs among `features` this plan does not include.
async fn barred(
    state: &AppsState,
    plan_id: Uuid,
    features: &BTreeSet<String>,
) -> Result<BTreeSet<String>, AppError> {
    let mut out = BTreeSet::new();
    for slug in features {
        if !plans::includes_feature(&state.db, plan_id, &app_features::key(slug))
            .await
            .map_err(internal)?
        {
            out.insert(slug.clone());
        }
    }
    Ok(out)
}

/// Make a piece of software a feature of plans (`app_<slug>`): customers then see and install
/// it only when the feature set of their plan includes it.
#[utoipa::path(post, path = "/api/v1/admin/marketplace/{slug}/feature", tag = "apps",
    operation_id = "adminAddSoftwareFeature", security(("session" = [])),
    params(("slug" = String, Path, description = "Software"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses((status = 204, description = "It is a feature (`app_<slug>`)"),
              (status = 404, description = "No such software", body = ProblemDetails, content_type = "application/problem+json"),
              (status = 409, description = "`builtin` or `unavailable`: nothing to install", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn admin_add_feature(
    State(state): State<AppsState>,
    Require(who, _): Require<AppsManage>,
    Path(slug): Path<String>,
) -> Result<StatusCode, AppError> {
    let s = find(&slug)?;
    installable(&s)?;
    app_features::add(&state.db, &s.slug, &s.name)
        .await
        .map_err(internal)?;
    builtpanel_audit::insert(
        &state.db,
        &AuditEntry::new("marketplace.feature_added", Outcome::Success)
            .actor(who.account_id())
            .target("marketplace", &s.slug),
    )
    .await
    .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Take the feature away: the software is governed by the offer alone again.
#[utoipa::path(delete, path = "/api/v1/admin/marketplace/{slug}/feature", tag = "apps",
    operation_id = "adminRemoveSoftwareFeature", security(("session" = [])),
    params(("slug" = String, Path, description = "Software"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses((status = 204, description = "Not a feature any more"),
              (status = 404, description = "No such software, or it is no feature", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn admin_remove_feature(
    State(state): State<AppsState>,
    Require(who, _): Require<AppsManage>,
    Path(slug): Path<String>,
) -> Result<StatusCode, AppError> {
    let s = find(&slug)?;
    if !app_features::remove(&state.db, &s.slug)
        .await
        .map_err(internal)?
    {
        return Err(AppError::not_found("feature"));
    }
    builtpanel_audit::insert(
        &state.db,
        &AuditEntry::new("marketplace.feature_removed", Outcome::Success)
            .actor(who.account_id())
            .target("marketplace", &s.slug),
    )
    .await
    .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Uninstall a piece of software: it is not offered and not a feature of plans any more (what
/// customers run keeps running).
#[utoipa::path(delete, path = "/api/v1/admin/marketplace/{slug}", tag = "apps",
    operation_id = "adminRemoveSoftware", security(("session" = [])),
    params(("slug" = String, Path, description = "Software"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses((status = 204, description = "Uninstalled"),
              (status = 404, description = "No such software", body = ProblemDetails, content_type = "application/problem+json")))]
pub async fn admin_remove(
    State(state): State<AppsState>,
    Require(who, _): Require<AppsManage>,
    Path(slug): Path<String>,
) -> Result<StatusCode, AppError> {
    let s = find(&slug)?;
    app_features::remove(&state.db, &s.slug)
        .await
        .map_err(internal)?;
    let reference = s.reference();
    if let Some(image) = images::list(&state.db, false)
        .await
        .map_err(internal)?
        .into_iter()
        .find(|i| i.reference == reference && i.enabled)
    {
        images::update(
            &state.db,
            image.id,
            &images::Write {
                name: &image.name,
                reference: "",
                default_port: image.default_port,
                default_memory_mb: image.default_memory_mb,
                note: &image.note,
                enabled: false,
            },
        )
        .await
        .map_err(|e| match e {
            images::WriteError::Taken => internal(std::io::Error::other("image name taken")),
            images::WriteError::Database(db) => internal(db),
        })?;
        builtpanel_audit::insert(
            &state.db,
            &containers::audit("marketplace.withdrawn", &who, image.id),
        )
        .await
        .map_err(internal)?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_logo_is_served_with_its_type_and_a_missing_one_is_404() {
        let response = logo(Path("redis".into())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers[header::CONTENT_TYPE], "image/gif");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(
            headers[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("sandbox")
        );
        assert!(logo(Path("no-such-thing".into())).await.is_err());
        assert_eq!(
            logo_url("redis").as_deref(),
            Some("/api/v1/public/marketplace/logos/redis")
        );
        assert_eq!(logo_url("no-such-thing"), None);
    }

    #[test]
    fn the_note_of_an_image_names_software_and_version() {
        assert_eq!(
            parse_note("marketplace:redis:8.0.2"),
            Some(("redis".into(), "8.0.2".into()))
        );
        assert_eq!(
            parse_note("marketplace:elasticsearch:9.2.0"),
            Some(("elasticsearch".into(), "9.2.0".into()))
        );
        assert_eq!(parse_note("a note an administrator wrote"), None);
        assert_eq!(parse_note("marketplace:nover"), None);
    }

    #[test]
    fn every_image_name_is_one_the_catalog_accepts() {
        for s in marketplace::embedded().unwrap_or_default() {
            if s.kind == Kind::Container {
                let name = image_name(&s);
                assert!(
                    name.len() <= 61
                        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn every_container_entry_is_acceptable_to_the_container_rules() {
        for s in marketplace::embedded().unwrap_or_default() {
            if s.kind == Kind::Container {
                assert!(
                    crate::runtime::check_env(&s.env).is_ok(),
                    "{} has an environment the container rules refuse",
                    s.slug
                );
                assert!(crate::runtime::valid_name(&s.slug), "{}", s.slug);
            }
        }
    }
}
