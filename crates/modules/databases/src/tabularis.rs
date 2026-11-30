//! The database studio (Tabularis web) of an account, signed in without a password.
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | POST | `/api/v1/client/databases/studio-link` | a client; the `databases` feature |
//! | POST | `/api/v1/admin/databases/{id}/studio-link` | `admin.databases.manage` |
//!
//! The answer is a link that signs the browser in to the account's own studio on its node,
//! `https://<studio_host>/<account>/`, with every MariaDB and PostgreSQL database of the account
//! open in it. The link carries a token that works once (the control plane tells the node only
//! the token's SHA-256) and five minutes at most; the session lasts `studio_session_minutes`. The
//! node makes temporary database accounts for the session and drops them when it ends. The name
//! the studio is served under is the setting `studio_host`; empty, the studio is off. An
//! administrator opens an account's studio from the list of every database (the studio shows
//! them as `admin:<name>`, and the audit log has it).

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use builtpanel_database::operations::{self, Status};
use builtpanel_domain::{Fqdn, TenantUsername};
use builtpanel_http_kit::{AppError, ProblemDetails};
use builtpanel_node_protocol::{DbEngine, Operation};
use builtpanel_rbac::{Principal, Require, permissions::DatabasesManage};
use builtpanel_session::rfc3339;
use builtpanel_settings::Scope;
use serde::Serialize;
use sha2::{Digest, Sha256};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    DatabasesState, Hosting, client_hosting, entry, hosting_of_database, internal, queue,
    require_feature, running,
};

/// How long the node may take to start the studio and give it the databases.
const WAIT: Duration = Duration::from_secs(90);
/// Sign-ins an account may start in ten minutes.
const MAX_PER_TEN_MINUTES: i64 = 20;

/// Routes for clients, with full paths.
pub fn client_router() -> Router<DatabasesState> {
    Router::new().route("/api/v1/client/databases/studio-link", post(client_link))
}

/// Routes for administrators, with full paths.
pub fn admin_router() -> Router<DatabasesState> {
    Router::new().route("/api/v1/admin/databases/{id}/studio-link", post(admin_link))
}

/// A link into the database studio.
#[derive(Debug, Serialize, ToSchema)]
pub struct StudioLink {
    /// Open this address (it works once).
    #[schema(example = "https://studio.example.com/alice/?bpsignon=...")]
    pub url: String,
    /// Until when the link can be opened (RFC 3339, UTC).
    #[schema(format = DateTime)]
    pub expires_at: String,
}

async fn settings(state: &DatabasesState) -> Result<(String, u32), AppError> {
    let mut conn = state.db.acquire().await.map_err(internal)?;
    let values = builtpanel_settings::get(&state.settings, &mut conn, "databases", Scope::Global)
        .await
        .map_err(internal)?;
    let host = values
        .get("studio_host")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let minutes = values
        .get("studio_session_minutes")
        .and_then(serde_json::Value::as_u64)
        .and_then(|m| u32::try_from(m).ok())
        .unwrap_or(120)
        .clamp(5, 720);
    Ok((host, minutes))
}

/// Open the account's database studio.
#[utoipa::path(
    post,
    path = "/api/v1/client/databases/studio-link",
    tag = "databases",
    operation_id = "clientOpenStudio",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses(
        (status = 200, description = "The link", body = StudioLink),
        (status = 403, description = "`client_only`, `csrf_failed` or `feature_disabled`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`studio_unavailable` or `tenant_not_running`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 429, description = "Too many sign-ins in a short time", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`studio_failed` (the node could not start it) or `node_busy` (it is not ready yet; try again)", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn client_link(
    State(state): State<DatabasesState>,
    who: Principal,
) -> Result<Json<StudioLink>, AppError> {
    let h = client_hosting(&state, &who).await?;
    require_feature(&state, &h, "databases", "Databases are").await?;
    let user = h.tenant.username.clone();
    link(&state, &h, &who, user).await.map(Json)
}

/// Open the database studio of the account a database belongs to.
#[utoipa::path(
    post,
    path = "/api/v1/admin/databases/{id}/studio-link",
    tag = "databases",
    operation_id = "adminOpenStudio",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "A database of the account"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    responses(
        (status = 200, description = "The link", body = StudioLink),
        (status = 403, description = "`permission_denied` (needs admin.databases.manage) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such database", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`studio_unavailable` or `tenant_not_running`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 429, description = "Too many sign-ins in a short time", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`studio_failed` or `node_busy`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_link(
    State(state): State<DatabasesState>,
    Require(who, _): Require<DatabasesManage>,
    Path(database_id): Path<Uuid>,
) -> Result<Json<StudioLink>, AppError> {
    let h = hosting_of_database(&state, database_id).await?;
    let name = builtpanel_database::users::get(&state.db, who.account_id())
        .await
        .map_err(internal)?
        .map(|u| u.username)
        .unwrap_or_else(|| "administrator".to_owned());
    let user: String = format!("admin:{name}")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '@'))
        .take(80)
        .collect();
    link(&state, &h, &who, user).await.map(Json)
}

/// A sign-in to the account's studio, as `user`.
async fn link(
    state: &DatabasesState,
    h: &Hosting,
    who: &Principal,
    user: String,
) -> Result<StudioLink, AppError> {
    running(h)?;
    let (host, minutes) = settings(state).await?;
    let host = Fqdn::parse(&host)
        .map_err(|_| {
            AppError::conflict(
                "studio_unavailable",
                "The database studio is not set up on this panel (Settings > Databases > Database studio address).",
            )
        })?
        .as_str()
        .to_owned();
    let recent: i64 = builtpanel_database::sqlx::query_scalar(
        "SELECT count(*) FROM operations
         WHERE tenant_id = $1 AND kind = 'open_studio' AND created_at > now() - interval '10 minutes'",
    )
    .bind(h.tenant.id)
    .fetch_one(&state.db)
    .await
    .map_err(internal)?;
    if recent >= MAX_PER_TEN_MINUTES {
        return Err(AppError::too_many_requests(
            "too_many_signins",
            "Too many studio sign-ins; wait a few minutes.",
            Duration::from_secs(300),
        ));
    }
    // Every ready database of the account on the node's own servers (a database on a server of
    // the account's own is reached with the account's own client).
    let mut mysql = Vec::new();
    let mut postgres = Vec::new();
    let own_mysql = super::server_for(state, h, DbEngine::Mysql)
        .await?
        .is_some();
    let own_postgres = super::server_for(state, h, DbEngine::Postgres)
        .await?
        .is_some();
    for db in builtpanel_database::databases::list(&state.db, h.tenant.id)
        .await
        .map_err(internal)?
    {
        if db.status != "ready" {
            continue;
        }
        match db.engine.as_str() {
            "postgres" if !own_postgres => postgres.push(db.name),
            "mysql" if !own_mysql => mysql.push(db.name),
            _ => {}
        }
    }
    let session_id = Uuid::new_v4();
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let token_hash: String = Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let tenant_name = TenantUsername::parse(&h.tenant.username).map_err(internal)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let open = queue(
        &mut tx,
        h,
        &Operation::OpenStudio {
            username: tenant_name.as_str().to_owned(),
            host: host.clone(),
            session_id,
            token_hash,
            session_minutes: minutes,
            user,
            mysql,
            postgres,
        },
        format!("studio:{}", session_id.simple()),
        who,
    )
    .await?;
    // Then the web server's route (a studio opened the first time gets its route now).
    let route = queue(
        &mut tx,
        h,
        &Operation::SetStudioHost {
            host: Some(host.clone()),
        },
        format!("studiohost:{}", session_id.simple()),
        who,
    )
    .await?;
    builtpanel_audit::insert(
        &mut *tx,
        &entry("database.studio_opened", who, h, "tenant", h.tenant.id),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;

    let started = std::time::Instant::now();
    let mut ends = 0;
    loop {
        let (mut open_done, mut route_done) = (false, false);
        for (id, done) in [(open, &mut open_done), (route, &mut route_done)] {
            let row = operations::get(&state.db, id)
                .await
                .map_err(internal)?
                .ok_or_else(|| internal(std::io::Error::other("an operation vanished")))?;
            match row.status {
                Status::Succeeded => {
                    *done = true;
                    if id == open {
                        ends = row
                            .output
                            .as_ref()
                            .and_then(|o| o.get("link_expires_at"))
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(0);
                    }
                }
                Status::Failed => {
                    return Err(AppError::unavailable(
                        "studio_failed",
                        "The node could not start the database studio.",
                    ));
                }
                Status::Pending | Status::Dispatched | Status::Retryable => {}
            }
        }
        if open_done && route_done {
            break;
        }
        if started.elapsed() > WAIT {
            return Err(AppError::unavailable(
                "node_busy",
                "The database studio is not ready yet; try again in a moment.",
            ));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(StudioLink {
        url: format!("https://{host}/{}/?bpsignon={token}", tenant_name.as_str()),
        expires_at: rfc3339(ends),
    })
}
