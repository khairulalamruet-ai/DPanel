//! The gate: lets a request that brings a key in, as the key's owner, when the key covers it.

use axum::{
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::{IntoResponse as _, Response},
};
use builtpanel_http_kit::AppError;
use builtpanel_session::{CsrfToken, KeyAuth, SessionData};
use sqlx::PgPool;

use crate::store;

/// The path of the MCP endpoint.
pub const MCP_PATH: &str = "/api/v1/mcp";

/// The key a request brings: `Some(Ok(key))`, `Some(Err)` for a bearer value that is not one
/// of ours in form, `None` without a key.
fn bearer(req: &Request) -> Option<Result<String, ()>> {
    let value = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?
        .trim();
    if !token.starts_with(store::PREFIX) {
        // Another kind of bearer token (e.g. the metrics token): not ours to judge.
        return None;
    }
    Some(
        store::looks_like_key(token)
            .then(|| token.to_owned())
            .ok_or(()),
    )
}

fn refused(code: &'static str, detail: &str) -> Response {
    AppError::authentication_failed(code, detail).into_response()
}

/// Middleware: see the crate's description.
pub async fn gate(State(db): State<PgPool>, mut req: Request, next: Next) -> Response {
    let Some(token) = bearer(&req) else {
        return next.run(req).await;
    };
    let Ok(token) = token else {
        return refused("invalid_api_key", "The API key is not valid.");
    };
    let found = match store::find(&db, &token).await {
        Ok(Some(found)) => found,
        Ok(None) => return refused("invalid_api_key", "The API key is not valid."),
        Err(e) => return AppError::internal(e).into_response(),
    };
    if found.expired {
        return refused("api_key_expired", "The API key has expired.");
    }
    let ip = builtpanel_http_kit::client_ip::current();
    if !store::ip_allowed(&found.key.allowed_ips, ip) {
        return AppError::forbidden(
            "api_key_address",
            "This API key may not be used from this address.",
        )
        .into_response();
    }
    let path = req.uri().path().to_owned();
    if path == MCP_PATH {
        match store::mcp_enabled(&db).await {
            Ok(true) => {}
            Ok(false) => {
                return AppError::forbidden("mcp_disabled", "The MCP server is switched off.")
                    .into_response();
            }
            Err(e) => return AppError::internal(e).into_response(),
        }
    } else {
        let catalog = crate::catalog();
        let Some(tool) = catalog.find(req.method().as_str(), &path) else {
            return AppError::forbidden("not_for_api_keys", "This cannot be done with an API key.")
                .into_response();
        };
        if !found.key.all_tools && !found.key.tools.contains(&tool.name) {
            return AppError::forbidden(
                "outside_key_scope",
                format!("This API key may not use `{}`.", tool.name),
            )
            .into_response();
        }
    }
    if let Err(e) = store::touch(&db, found.key.id).await {
        tracing::warn!(error = %e, "api key use not recorded");
    }
    // The key alone speaks for the request: a browser's session cookie is not mixed in.
    req.headers_mut().remove(header::COOKIE);
    req.extensions_mut().insert(KeyAuth(SessionData {
        id: found.key.id,
        account_id: found.account_id,
        created_at: found.created_unix,
        last_seen_at: found.created_unix,
        absolute_expires_at: i64::MAX,
        csrf_token: CsrfToken::default(),
        auth_time: 0,
        impersonator: None,
    }));
    next.run(req).await
}
