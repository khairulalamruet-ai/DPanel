//! The MCP endpoint (`POST /api/v1/mcp`): the Model Context Protocol's "streamable HTTP"
//! transport, answered with plain JSON. It offers the tools the caller's key covers
//! (`tools/list`) and runs them (`tools/call`) by handing an ordinary API request, with the same
//! key, to the panel's own router, so every call passes the gate and the owner's roles again.

use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use builtpanel_http_kit::AppError;
use builtpanel_session::KeyAuth;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::Tool;

/// The protocol versions this endpoint speaks, newest first.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// The most of a tool's answer handed back.
const MAX_ANSWER: usize = 256 * 1024;

fn reply(id: &Value, result: Value) -> Response {
    axum::Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn fail(id: &Value, code: i64, message: &str) -> Response {
    axum::Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))
        .into_response()
}

/// `GET /api/v1/mcp`: this server opens no event stream.
pub async fn no_stream() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

/// `POST /api/v1/mcp`.
pub async fn handle(
    State(db): State<PgPool>,
    key: Option<Extension<KeyAuth>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(Extension(KeyAuth(session))) = key else {
        return AppError::authentication_failed(
            "api_key_required",
            "The MCP server needs an API key (Authorization: Bearer bpk_...).",
        )
        .into_response();
    };
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return fail(&Value::Null, -32700, "Parse error");
    };
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return fail(&Value::Null, -32600, "Invalid request");
    };
    let Some(id) = msg.get("id").cloned() else {
        // A notification (`notifications/initialized`, ...): nothing to answer.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let version = VERSIONS
                .iter()
                .find(|v| **v == asked)
                .copied()
                .unwrap_or(VERSIONS[1]);
            reply(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "built-panel", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Tools of the Built Panel API. Each tool is one API operation; its arguments are the operation's path and query parameters, and `body` for its JSON body."
                }),
            )
        }
        "ping" => reply(&id, json!({})),
        "tools/list" => match allowed(&db, &session).await {
            Ok(tools) => reply(
                &id,
                json!({ "tools": tools.iter().map(|t| json!({
                    "name": t.name,
                    "title": format!("{} {}", t.method, t.path),
                    "description": t.description,
                    "inputSchema": t.input_schema,
                    "annotations": { "readOnlyHint": !t.changes, "destructiveHint": t.method == "DELETE" },
                })).collect::<Vec<_>>() }),
            ),
            Err(e) => {
                tracing::warn!(error = %e, "mcp tools/list failed");
                fail(&id, -32603, "Internal error")
            }
        },
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return fail(&id, -32602, "The tool's name is missing.");
            };
            let args = params
                .get("arguments")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let tools = match allowed(&db, &session).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(error = %e, "mcp tools/call failed");
                    return fail(&id, -32603, "Internal error");
                }
            };
            let Some(tool) = tools.iter().find(|t| t.name == name) else {
                return fail(&id, -32602, &format!("Unknown tool: {name}"));
            };
            match call(tool, &args, &headers).await {
                Ok((status, text)) => reply(
                    &id,
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": !status.is_success(),
                    }),
                ),
                Err(why) => reply(
                    &id,
                    json!({ "content": [{ "type": "text", "text": why }], "isError": true }),
                ),
            }
        }
        _ => fail(&id, -32601, "Method not found"),
    }
}

/// The tools the caller's key covers, within the owner's areas of the API.
async fn allowed(
    db: &PgPool,
    session: &builtpanel_session::SessionData,
) -> Result<Vec<Tool>, sqlx::Error> {
    let kind = crate::account_kind(db, session.account_id).await?;
    let areas = crate::areas_for(&kind);
    let key = sqlx::query_as::<_, (bool, Vec<String>)>(
        "SELECT all_tools, tools FROM api_keys WHERE id = $1",
    )
    .bind(session.id)
    .fetch_optional(db)
    .await?;
    let Some((all, names)) = key else {
        return Ok(Vec::new());
    };
    Ok(crate::catalog()
        .all()
        .iter()
        .filter(|t| areas.contains(&t.area) && (all || names.contains(&t.name)))
        .cloned()
        .collect())
}

/// Bytes kept as they are in a URL part; the rest is percent-encoded.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The API request a tool call stands for.
pub(crate) fn request_of(
    tool: &Tool,
    args: &Map<String, Value>,
) -> Result<(String, Option<Value>), String> {
    let mut path = tool.path.clone();
    for p in &tool.path_params {
        let v = args
            .get(p)
            .filter(|v| !v.is_null())
            .ok_or_else(|| format!("The argument `{p}` is missing."))?;
        path = path.replace(&format!("{{{p}}}"), &encode(&text_of(v)));
    }
    let mut query = Vec::new();
    for q in &tool.query_params {
        match args.get(q) {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for i in items {
                    query.push(format!("{}={}", encode(q), encode(&text_of(i))));
                }
            }
            Some(v) => query.push(format!("{}={}", encode(q), encode(&text_of(v)))),
        }
    }
    if !query.is_empty() {
        path = format!("{path}?{}", query.join("&"));
    }
    let body = tool
        .has_body
        .then(|| args.get("body").cloned().unwrap_or_else(|| json!({})));
    Ok((path, body))
}

async fn call(
    tool: &Tool,
    args: &Map<String, Value>,
    headers: &HeaderMap,
) -> Result<(StatusCode, String), String> {
    let router = crate::router().ok_or_else(|| "The panel is still starting.".to_owned())?;
    let (uri, body) = request_of(tool, args)?;
    let mut req = Request::builder().method(tool.method.as_str()).uri(uri);
    if let Some(auth) = headers.get(header::AUTHORIZATION) {
        req = req.header(header::AUTHORIZATION, auth);
    }
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .map_err(|e| e.to_string())?;
    let res = match router.oneshot(req).await {
        Ok(res) => res,
        Err(never) => match never {},
    };
    let status = res.status();
    let bytes = to_bytes(res.into_body(), MAX_ANSWER * 4)
        .await
        .map_err(|_| "The answer is too big to hand back.".to_owned())?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.len() > MAX_ANSWER {
        let mut cut = MAX_ANSWER;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("\n... (cut: the answer was too long)");
    }
    if text.is_empty() {
        text = format!(
            "{} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        );
    }
    Ok((status, text))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::Catalog;

    #[test]
    fn tool_calls_become_api_requests() {
        let c = Catalog::from_openapi(
            &json!({ "paths": { "/api/v1/admin/users/{id}/notes": { "post": {
            "operationId": "addNote", "tags": ["users"],
            "parameters": [
                { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } },
                { "name": "tag", "in": "query", "schema": { "type": "array" } }
            ],
            "requestBody": { "content": { "application/json": { "schema": { "type": "object" } } } }
        } } } }),
        );
        let t = c.get("addNote").unwrap();
        let args = json!({ "id": "a b/c", "tag": ["x", "y&z"], "body": { "text": "hi" } });
        let (uri, body) = request_of(t, args.as_object().unwrap()).unwrap();
        assert_eq!(uri, "/api/v1/admin/users/a%20b%2Fc/notes?tag=x&tag=y%26z");
        assert_eq!(body, Some(json!({ "text": "hi" })));
        assert!(request_of(t, &Map::new()).is_err());
    }
}
