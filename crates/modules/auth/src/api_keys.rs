//! An account's API keys and the MCP switch (T18.11).
//!
//! | Method | Path | Auth |
//! |---|---|---|
//! | GET | `/api/v1/account/api-keys` | session |
//! | POST | `/api/v1/account/api-keys` | session, sudo mode |
//! | PUT | `/api/v1/account/api-keys/{id}` | session, sudo mode |
//! | POST | `/api/v1/account/api-keys/delete` | session |
//! | GET | `/api/v1/account/api-tools` | session |
//! | PUT | `/api/v1/admin/api-keys/settings` | `admin.settings.manage` |
//! | POST, GET | `/api/v1/mcp` | an API key |
//!
//! None of these can be reached with a key (except the MCP endpoint itself): keys are made and
//! changed only from a signed-in session, and making or widening one asks for sudo mode.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
};
use builtpanel_api_keys::{Area, store};
use builtpanel_audit::{AuditEntry, Outcome};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{Require, permissions::SettingsManage};
use builtpanel_session::{Authenticated, RecentAuth};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::AuthState;

pub(crate) fn router() -> Router<AuthState> {
    Router::new()
        .route("/api/v1/account/api-keys", get(list).post(create))
        .route("/api/v1/account/api-keys/{id}", put(update))
        .route("/api/v1/account/api-keys/delete", post(remove))
        .route("/api/v1/account/api-tools", get(tools))
        .route("/api/v1/admin/api-keys/settings", put(settings))
        .route(
            builtpanel_api_keys::gate::MCP_PATH,
            post(builtpanel_api_keys::mcp::handle).get(builtpanel_api_keys::mcp::no_stream),
        )
}

/// The most tools, addresses and keys in one request.
const MAX_LIST: usize = 1000;

/// Which keys to list.
#[derive(Debug, Deserialize, IntoParams)]
pub struct KindQuery {
    /// `api` or `mcp`; every key when left out.
    pub kind: Option<String>,
}

/// An account's keys.
#[derive(Debug, Serialize, ToSchema)]
pub struct ApiKeyList {
    /// Newest first.
    pub keys: Vec<store::ApiKey>,
}

/// A new key.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewApiKey {
    /// `api` (listed under API Keys) or `mcp` (listed under MCP Configuration).
    pub kind: String,
    /// Notes: what the key is for (1 to 200 characters).
    pub name: String,
    /// Every tool, now and later.
    #[serde(default)]
    pub all_tools: bool,
    /// The tools (operation ids) when not every one.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Addresses or networks (CIDR) it may be used from; empty is anywhere.
    #[serde(default)]
    pub allowed_ips: Vec<String>,
    /// Days until it stops working (1 to 3650); never when left out.
    #[serde(default)]
    pub expires_in_days: Option<u32>,
}

/// What a key may do, changed.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ApiKeyChange {
    /// Notes.
    pub name: String,
    /// Every tool.
    #[serde(default)]
    pub all_tools: bool,
    /// The tools.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Where it may be used from.
    #[serde(default)]
    pub allowed_ips: Vec<String>,
}

/// A key just made: its text is shown this once and kept nowhere.
#[derive(Debug, Serialize, ToSchema)]
pub struct CreatedApiKey {
    /// The key.
    pub key: store::ApiKey,
    /// Its text (`bpk_...`): the `Authorization: Bearer` value.
    pub secret: String,
}

/// Keys to remove.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ApiKeyIds {
    /// The keys' ids.
    pub ids: Vec<Uuid>,
}

/// How many keys went.
#[derive(Debug, Serialize, ToSchema)]
pub struct Deleted {
    /// The number removed.
    pub deleted: u64,
}

/// One tool a key may be given.
#[derive(Debug, Serialize, ToSchema)]
pub struct ToolView {
    /// Its name (the API operation's id).
    pub name: String,
    /// HTTP method.
    pub method: String,
    /// The API path.
    pub path: String,
    /// Its category (the API's tag).
    pub category: String,
    /// What it does.
    pub description: String,
    /// Whether it changes something.
    pub changes: bool,
}

/// The tools the signed-in account may give its keys, and the MCP endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct ApiTools {
    /// By category, then name.
    pub tools: Vec<ToolView>,
    /// Whether the MCP endpoint answers.
    pub mcp_enabled: bool,
    /// The MCP endpoint's path (`/api/v1/mcp`), on this panel's address.
    pub mcp_path: String,
}

/// The MCP switch.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpSettings {
    /// Whether the MCP endpoint answers (for every account).
    pub mcp_enabled: bool,
}

async fn areas(state: &AuthState, account: Uuid) -> Result<Vec<Area>, AppError> {
    let kind = builtpanel_api_keys::account_kind(&state.db, account)
        .await
        .map_err(AppError::internal)?;
    Ok(builtpanel_api_keys::areas_for(&kind))
}

/// Checks a grant; the tools must be the account's to give.
fn grant_of(
    name: &str,
    all_tools: bool,
    tools: &[String],
    ips: &[String],
    areas: &[Area],
) -> Result<store::Grant, AppError> {
    let mut errors = Vec::new();
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        errors.push(FieldError::new(
            "name",
            "invalid_name",
            "Write 1 to 200 characters.",
        ));
    }
    if !all_tools && tools.is_empty() {
        errors.push(FieldError::new(
            "tools",
            "no_tools",
            "Choose at least one tool.",
        ));
    }
    if tools.len() > MAX_LIST || ips.len() > 50 {
        errors.push(FieldError::new(
            "tools",
            "too_many",
            "The list is too long.",
        ));
    }
    // With every tool chosen the list is not used, so it is not checked either.
    let unknown = if all_tools {
        Vec::new()
    } else {
        builtpanel_api_keys::catalog().unknown(tools, areas)
    };
    if !unknown.is_empty() {
        errors.push(FieldError::new(
            "tools",
            "unknown_tool",
            format!("Not tools this account can give: {}", unknown.join(", ")),
        ));
    }
    let ips: Vec<String> = ips
        .iter()
        .map(|i| i.trim().to_owned())
        .filter(|i| !i.is_empty())
        .collect();
    if let Some(bad) = ips.iter().find(|i| !store::valid_ip_rule(i)) {
        errors.push(FieldError::new(
            "allowed_ips",
            "invalid_address",
            format!("`{bad}` is not an address or a network (203.0.113.7, 203.0.113.0/24)."),
        ));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    let mut tools: Vec<String> = if all_tools {
        Vec::new()
    } else {
        tools.to_vec()
    };
    tools.sort();
    tools.dedup();
    Ok(store::Grant {
        name: name.to_owned(),
        all_tools,
        tools,
        allowed_ips: ips,
    })
}

/// List the signed-in account's API keys (never their text).
#[utoipa::path(
    get, path = "/api/v1/account/api-keys", tag = "api-keys", operation_id = "listApiKeys",
    security(("session" = [])), params(KindQuery),
    responses(
        (status = 200, description = "The keys, newest first", body = ApiKeyList),
        (status = 401, description = "Not logged in", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<AuthState>,
    Authenticated(session): Authenticated,
    Query(q): Query<KindQuery>,
) -> Result<Json<ApiKeyList>, AppError> {
    let keys = store::list(&state.db, session.account_id, q.kind.as_deref())
        .await
        .map_err(AppError::internal)?;
    Ok(Json(ApiKeyList { keys }))
}

/// Make an API key. Its text is in the answer only: keep it, it cannot be shown again.
#[utoipa::path(
    post, path = "/api/v1/account/api-keys", tag = "api-keys", operation_id = "createApiKey",
    security(("session" = [])), request_body = NewApiKey,
    responses(
        (status = 201, description = "The key and, this once, its text", body = CreatedApiKey),
        (status = 403, description = "`reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`too_many_keys`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn create(
    State(state): State<AuthState>,
    RecentAuth(session): RecentAuth,
    Json(req): Json<NewApiKey>,
) -> Result<(StatusCode, Json<CreatedApiKey>), AppError> {
    if !matches!(req.kind.as_str(), "api" | "mcp") {
        return Err(AppError::validation(vec![FieldError::new(
            "kind",
            "invalid_kind",
            "Use api or mcp.",
        )]));
    }
    if req
        .expires_in_days
        .is_some_and(|d| !(1..=3650).contains(&d))
    {
        return Err(AppError::validation(vec![FieldError::new(
            "expires_in_days",
            "invalid_days",
            "Use 1 to 3650 days.",
        )]));
    }
    let areas = areas(&state, session.account_id).await?;
    let grant = grant_of(
        &req.name,
        req.all_tools,
        &req.tools,
        &req.allowed_ips,
        &areas,
    )?;
    let secret = store::generate().map_err(|e| AppError::internal(e.to_string()))?;
    let key = store::create(
        &state.db,
        session.account_id,
        &req.kind,
        &secret,
        &grant,
        req.expires_in_days,
    )
    .await
    .map_err(AppError::internal)?
    .ok_or_else(|| {
        AppError::conflict(
            "too_many_keys",
            format!("An account may have at most {} keys.", store::MAX_KEYS),
        )
    })?;
    state
        .audit
        .record_or_log(
            AuditEntry::new("auth.api_key_created", Outcome::Success)
                .actor(session.account_id)
                .target("api_key", key.id)
                .metadata(serde_json::json!({
                    "kind": key.kind, "prefix": key.prefix, "all_tools": key.all_tools,
                    "tools": key.tools.len(), "allowed_ips": key.allowed_ips,
                })),
        )
        .await;
    Ok((StatusCode::CREATED, Json(CreatedApiKey { key, secret })))
}

/// Change what one of the signed-in account's keys may do.
#[utoipa::path(
    put, path = "/api/v1/account/api-keys/{id}", tag = "api-keys", operation_id = "updateApiKey",
    security(("session" = [])), request_body = ApiKeyChange,
    params(("id" = Uuid, Path, description = "The key's id")),
    responses(
        (status = 200, description = "The key", body = store::ApiKey),
        (status = 403, description = "`reauth_required` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such key", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn update(
    State(state): State<AuthState>,
    RecentAuth(session): RecentAuth,
    Path(id): Path<Uuid>,
    Json(req): Json<ApiKeyChange>,
) -> Result<Json<store::ApiKey>, AppError> {
    let areas = areas(&state, session.account_id).await?;
    let grant = grant_of(
        &req.name,
        req.all_tools,
        &req.tools,
        &req.allowed_ips,
        &areas,
    )?;
    let key = store::update(&state.db, session.account_id, id, &grant)
        .await
        .map_err(AppError::internal)?
        .ok_or_else(|| AppError::not_found("api_key"))?;
    state
        .audit
        .record_or_log(
            AuditEntry::new("auth.api_key_changed", Outcome::Success)
                .actor(session.account_id)
                .target("api_key", key.id)
                .metadata(serde_json::json!({
                    "all_tools": key.all_tools, "tools": key.tools.len(), "allowed_ips": key.allowed_ips,
                })),
        )
        .await;
    Ok(Json(key))
}

/// Remove some of the signed-in account's keys; they stop working at once.
#[utoipa::path(
    post, path = "/api/v1/account/api-keys/delete", tag = "api-keys", operation_id = "deleteApiKeys",
    security(("session" = [])), request_body = ApiKeyIds,
    responses(
        (status = 200, description = "How many went", body = Deleted),
        (status = 403, description = "`csrf_failed`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn remove(
    State(state): State<AuthState>,
    Authenticated(session): Authenticated,
    Json(req): Json<ApiKeyIds>,
) -> Result<Json<Deleted>, AppError> {
    if req.ids.len() > MAX_LIST {
        return Err(AppError::validation(vec![FieldError::new(
            "ids",
            "too_many",
            "The list is too long.",
        )]));
    }
    let deleted = store::delete(&state.db, session.account_id, &req.ids)
        .await
        .map_err(AppError::internal)?;
    if deleted > 0 {
        state
            .audit
            .record_or_log(
                AuditEntry::new("auth.api_keys_deleted", Outcome::Success)
                    .actor(session.account_id)
                    .metadata(serde_json::json!({ "ids": req.ids, "deleted": deleted })),
            )
            .await;
    }
    Ok(Json(Deleted { deleted }))
}

/// The tools the signed-in account may give its keys (its own area of the API), and whether
/// the MCP endpoint answers.
#[utoipa::path(
    get, path = "/api/v1/account/api-tools", tag = "api-keys", operation_id = "listApiTools",
    security(("session" = [])),
    responses(
        (status = 200, description = "The tools", body = ApiTools),
        (status = 401, description = "Not logged in", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn tools(
    State(state): State<AuthState>,
    Authenticated(session): Authenticated,
) -> Result<Json<ApiTools>, AppError> {
    let areas = areas(&state, session.account_id).await?;
    let tools = builtpanel_api_keys::catalog()
        .all()
        .iter()
        .filter(|t| areas.contains(&t.area))
        .map(|t| ToolView {
            name: t.name.clone(),
            method: t.method.clone(),
            path: t.path.clone(),
            category: t.category.clone(),
            description: t.description.clone(),
            changes: t.changes,
        })
        .collect();
    let mcp_enabled = store::mcp_enabled(&state.db)
        .await
        .map_err(AppError::internal)?;
    Ok(Json(ApiTools {
        tools,
        mcp_enabled,
        mcp_path: builtpanel_api_keys::gate::MCP_PATH.to_owned(),
    }))
}

/// Switch the MCP endpoint on or off for every account. Switched off, keys still reach the
/// REST API.
#[utoipa::path(
    put, path = "/api/v1/admin/api-keys/settings", tag = "api-keys", operation_id = "updateMcpSettings",
    security(("session" = [])), request_body = McpSettings,
    responses(
        (status = 200, description = "The switch", body = McpSettings),
        (status = 403, description = "`permission_denied` or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn settings(
    State(state): State<AuthState>,
    Require(who, _): Require<SettingsManage>,
    Json(req): Json<McpSettings>,
) -> Result<Json<McpSettings>, AppError> {
    store::set_mcp_enabled(&state.db, req.mcp_enabled)
        .await
        .map_err(AppError::internal)?;
    state
        .audit
        .record_or_log(
            AuditEntry::new("auth.mcp_switched", Outcome::Success)
                .actor(who.account_id())
                .metadata(serde_json::json!({ "mcp_enabled": req.mcp_enabled })),
        )
        .await;
    Ok(Json(req))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn grants_are_checked() {
        let areas = [Area::Admin, Area::Shared];
        let e = grant_of(" ", false, &[], &["x".into()], &areas).unwrap_err();
        assert_eq!(e.code(), "validation_failed");
        let g = grant_of(
            " ci ",
            true,
            &["a".into()],
            &[" 10.0.0.0/8 ".into(), String::new()],
            &areas,
        )
        .unwrap();
        assert_eq!(
            (g.name.as_str(), g.tools.len(), g.allowed_ips),
            ("ci", 0, vec!["10.0.0.0/8".to_owned()])
        );
    }
}
