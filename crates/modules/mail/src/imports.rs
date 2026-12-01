//! A mailbox's old mail, brought in from a Maildir archive.
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | POST | `/api/v1/email/mailboxes/{id}/imports` | the owner; the `email` feature |
//! | GET | `/api/v1/email/imports/{id}` | the owner |
//! | PUT | `/api/v1/email/imports/{id}/chunks/{n}` | the owner |
//! | POST | `/api/v1/email/imports/{id}/complete` | the owner |
//! | GET | `/api/v1/public/mail-imports/{id}/data` | the node, with the import's one-time token |
//!
//! The archive is a tar.gz of one mailbox's Maildir (`cur/`, `new/`, `.Folder/cur/`...), as
//! cPanel and Webuzo keep it. It is uploaded in chunks of at most [`MAX_CHUNK_BYTES`], in order,
//! to the control plane's spool; when it is whole its size and SHA-256 are checked and the node is
//! asked to fetch it (`import_mail`) with a token only that import knows. The node puts the
//! messages into the mailbox, folder by folder, with their marks. How it goes is the operation's
//! status; once it has ended the file and the token are gone.

use std::path::{Path as FsPath, PathBuf};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
    routing::{get, post, put},
};
use builtpanel_database::{
    mail::{self as mail_store},
    mail_imports::{self as store, MailImport},
    operations::{self, NewOperation, Status},
};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_node_protocol::Operation;
use builtpanel_rbac::Principal;
use builtpanel_session::rfc3339;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tower::ServiceExt as _;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{MailState, audit, field, hosting, internal};

/// The largest chunk of an upload.
pub const MAX_CHUNK_BYTES: usize = 8 * 1024 * 1024;
/// The largest archive (50 GiB).
const MAX_ARCHIVE_BYTES: i64 = 50 * 1024 * 1024 * 1024;
/// How long the node's work may wait and run.
const OPERATION_TTL_SECS: i32 = 8 * 3600;

/// Where an archive waits.
#[must_use]
pub fn spool_path(dir: &FsPath, id: Uuid) -> PathBuf {
    dir.join("mail")
        .join(format!("{}.mail.tar.gz", id.simple()))
}

/// Routes for the mailbox's owner.
pub fn client_router() -> Router<MailState> {
    Router::new()
        .route("/api/v1/email/mailboxes/{id}/imports", post(start_import))
        .route("/api/v1/email/imports/{id}", get(get_import))
        .route(
            "/api/v1/email/imports/{id}/chunks/{n}",
            put(put_chunk).layer(DefaultBodyLimit::max(MAX_CHUNK_BYTES)),
        )
        .route("/api/v1/email/imports/{id}/complete", post(complete_import))
}

/// The route the node fetches an archive from (the token is the credential).
pub fn public_router() -> Router<MailState> {
    Router::new().route("/api/v1/public/mail-imports/{id}/data", get(download))
}

/// A mail import.
#[derive(Debug, Serialize, ToSchema)]
pub struct MailImportView {
    /// Id.
    pub id: Uuid,
    /// The mailbox.
    pub mailbox_id: Uuid,
    /// `uploading`, `queued`, `running`, `done`, `failed` or `cancelled`.
    pub status: String,
    /// The archive's size.
    pub size_bytes: i64,
    /// Bytes received.
    pub received_bytes: i64,
    /// The chunk to send next (while `uploading`).
    pub next_chunk: i32,
    /// The largest chunk accepted.
    pub max_chunk_bytes: usize,
    /// Messages put into the mailbox (when `done`).
    pub messages: i64,
    /// Folders made for them.
    pub folders: i64,
    /// Messages left out (too big, or refused).
    pub skipped: i64,
    /// Why it failed.
    pub error: Option<String>,
    /// RFC 3339, UTC.
    #[schema(format = DateTime)]
    pub created_at: String,
}

/// What an import is now: its row, and the node's operation once queued. The file and the token
/// are let go once the operation has ended.
async fn view_of(state: &MailState, i: MailImport) -> Result<MailImportView, AppError> {
    let mut view = MailImportView {
        id: i.id,
        mailbox_id: i.mailbox_id,
        status: i.status.clone(),
        size_bytes: i.size_bytes,
        received_bytes: i.received_bytes,
        next_chunk: i.next_chunk,
        max_chunk_bytes: MAX_CHUNK_BYTES,
        messages: 0,
        folders: 0,
        skipped: 0,
        error: i.error.clone(),
        created_at: rfc3339(i.created_at),
    };
    if i.status != "queued" {
        return Ok(view);
    }
    let Some(op) = i.operation_id else {
        return Ok(view);
    };
    let row = operations::get(&state.db, op).await.map_err(internal)?;
    let Some(row) = row else {
        view.status = "failed".to_owned();
        view.error = Some("the node's work was lost".to_owned());
        return Ok(view);
    };
    match row.status {
        Status::Pending | Status::Retryable => view.status = "queued".to_owned(),
        Status::Dispatched => view.status = "running".to_owned(),
        Status::Succeeded => {
            view.status = "done".to_owned();
            let out = row.output.unwrap_or_default();
            let n = |k: &str| out.get(k).and_then(serde_json::Value::as_i64).unwrap_or(0);
            (view.messages, view.folders, view.skipped) =
                (n("messages"), n("folders"), n("skipped"));
        }
        Status::Failed => {
            view.status = "failed".to_owned();
            view.error = row
                .error
                .as_ref()
                .and_then(|e| e.get("message"))
                .and_then(serde_json::Value::as_str)
                .map(|m| m.chars().take(500).collect());
        }
    }
    if matches!(view.status.as_str(), "done" | "failed") {
        let _ = tokio::fs::remove_file(spool_path(&state.spool_dir, i.id)).await;
        store::forget_token(&state.db, i.id)
            .await
            .map_err(internal)?;
    }
    Ok(view)
}

async fn owned(state: &MailState, tenant: Uuid, id: Uuid) -> Result<MailImport, AppError> {
    store::get(&state.db, tenant, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::not_found("mail_import"))
}

/// An import to start.
#[derive(Debug, Deserialize, ToSchema)]
pub struct StartMailImport {
    /// The archive's size in bytes.
    pub size_bytes: i64,
    /// Its SHA-256, 64 hex digits.
    pub sha256: String,
}

/// Start bringing old mail into a mailbox: the archive is then sent in chunks.
#[utoipa::path(
    post, path = "/api/v1/email/mailboxes/{id}/imports", tag = "email",
    operation_id = "clientStartMailImport", security(("session" = [])),
    params(("id" = Uuid, Path, description = "Mailbox id"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = StartMailImport,
    responses(
        (status = 201, description = "Started; send the chunks", body = MailImportView),
        (status = 404, description = "No such mailbox", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 409, description = "`mailbox_not_ready` or `imports_unavailable`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A bad size or checksum", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn start_import(
    State(state): State<MailState>,
    who: Principal,
    Path(id): Path<Uuid>,
    Json(req): Json<StartMailImport>,
) -> Result<(StatusCode, Json<MailImportView>), AppError> {
    let h = hosting(&state, &who).await?;
    let mailbox = mail_store::mailbox(&state.db, h.tenant.id, id)
        .await
        .map_err(internal)?
        .filter(|m| m.state != "removing")
        .ok_or_else(|| AppError::not_found("mailbox"))?;
    if mailbox.state != "active" {
        return Err(AppError::conflict(
            "mailbox_not_ready",
            "The mailbox is not ready yet; try again in a moment.",
        ));
    }
    if state.agent_url.is_none() {
        return Err(AppError::conflict(
            "imports_unavailable",
            "Imports are not set up on this panel (agent.public_url).",
        ));
    }
    if !(1..=MAX_ARCHIVE_BYTES).contains(&req.size_bytes) {
        return Err(field(
            "size_bytes",
            "out_of_range",
            "The archive must be 1 byte to 50 GB.",
        ));
    }
    let sha = req.sha256.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(field(
            "sha256",
            "invalid",
            "Give the SHA-256 as 64 hex digits.",
        ));
    }
    let made = store::start(&state.db, h.tenant.id, mailbox.id, req.size_bytes, &sha)
        .await
        .map_err(internal)?;
    audit(
        &state,
        "mailbox.import_started",
        &who,
        Some(h.tenant.id),
        "mail_import",
        made.id,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(view_of(&state, made).await?)))
}

/// Where an import stands.
#[utoipa::path(
    get, path = "/api/v1/email/imports/{id}", tag = "email",
    operation_id = "clientGetMailImport", security(("session" = [])),
    params(("id" = Uuid, Path, description = "Import id")),
    responses(
        (status = 200, description = "The import", body = MailImportView),
        (status = 404, description = "No such import", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn get_import(
    State(state): State<MailState>,
    who: Principal,
    Path(id): Path<Uuid>,
) -> Result<Json<MailImportView>, AppError> {
    let h = hosting(&state, &who).await?;
    let i = owned(&state, h.tenant.id, id).await?;
    Ok(Json(view_of(&state, i).await?))
}

/// One chunk of the archive (chunk 0, 1, 2, ..., each at most 8 MiB).
#[utoipa::path(
    put, path = "/api/v1/email/imports/{id}/chunks/{n}", tag = "email",
    operation_id = "clientPutMailImportChunk", security(("session" = [])),
    params(("id" = Uuid, Path, description = "Import id"), ("n" = i32, Path, description = "Chunk number"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 200, description = "Kept", body = MailImportView),
        (status = 409, description = "`not_uploading` or `wrong_chunk`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Empty, or more than announced", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn put_chunk(
    State(state): State<MailState>,
    who: Principal,
    Path((id, n)): Path<(Uuid, i32)>,
    body: Bytes,
) -> Result<Json<MailImportView>, AppError> {
    let h = hosting(&state, &who).await?;
    let i = owned(&state, h.tenant.id, id).await?;
    if i.status != "uploading" {
        return Err(AppError::conflict(
            "not_uploading",
            "This import takes no more data.",
        ));
    }
    if n != i.next_chunk {
        return Err(AppError::conflict(
            "wrong_chunk",
            format!("Chunk {} is expected next.", i.next_chunk),
        ));
    }
    if body.is_empty() {
        return Err(AppError::validation(vec![FieldError::new(
            "body",
            "empty_chunk",
            "A chunk has at least one byte.",
        )]));
    }
    let total = i
        .received_bytes
        .saturating_add(i64::try_from(body.len()).unwrap_or(i64::MAX));
    if total > i.size_bytes {
        return Err(AppError::validation(vec![FieldError::new(
            "body",
            "too_much_data",
            "More data than the archive was said to have.",
        )]));
    }
    let path = spool_path(&state.spool_dir, id);
    write_at(&path, i.received_bytes, &body)
        .await
        .map_err(internal)?;
    if !store::chunk_written(&state.db, id, n, total)
        .await
        .map_err(internal)?
    {
        return Err(AppError::conflict(
            "wrong_chunk",
            "Another request sent this chunk first; ask for the import to see where it stands.",
        ));
    }
    Ok(Json(
        view_of(&state, owned(&state, h.tenant.id, id).await?).await?,
    ))
}

async fn write_at(path: &FsPath, offset: i64, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .await?;
    let at = u64::try_from(offset).unwrap_or(0);
    file.set_len(at).await?;
    tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(at)).await?;
    file.write_all(data).await?;
    file.sync_data().await
}

async fn checksum(path: PathBuf) -> std::io::Result<String> {
    tokio::task::spawn_blocking(move || {
        use std::io::Read as _;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    })
    .await
    .map_err(std::io::Error::other)?
}

/// The archive is whole: it is checked and the node is asked to put the mail in.
#[utoipa::path(
    post, path = "/api/v1/email/imports/{id}/complete", tag = "email",
    operation_id = "clientCompleteMailImport", security(("session" = [])),
    params(("id" = Uuid, Path, description = "Import id"), ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    responses(
        (status = 202, description = "Queued; follow `status`", body = MailImportView),
        (status = 409, description = "`not_uploading` or `incomplete`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "`checksum_mismatch`: the import has ended; start again", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn complete_import(
    State(state): State<MailState>,
    who: Principal,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<MailImportView>), AppError> {
    let h = hosting(&state, &who).await?;
    let i = owned(&state, h.tenant.id, id).await?;
    if i.status != "uploading" {
        return Err(AppError::conflict(
            "not_uploading",
            "This import takes no more data.",
        ));
    }
    if i.received_bytes != i.size_bytes {
        return Err(AppError::conflict(
            "incomplete",
            format!(
                "{} of {} bytes have arrived.",
                i.received_bytes, i.size_bytes
            ),
        ));
    }
    let Some(agent_url) = state.agent_url.clone() else {
        return Err(AppError::conflict(
            "imports_unavailable",
            "Imports are not set up on this panel (agent.public_url).",
        ));
    };
    let path = spool_path(&state.spool_dir, id);
    if checksum(path.clone()).await.map_err(internal)? != i.sha256 {
        let _ = store::end(
            &state.db,
            id,
            "failed",
            Some("the archive does not match its checksum"),
        )
        .await;
        let _ = tokio::fs::remove_file(&path).await;
        return Err(AppError::validation(vec![FieldError::new(
            "sha256",
            "checksum_mismatch",
            "The archive that arrived does not match its checksum; start again.",
        )]));
    }
    let mailbox = mail_store::mailbox(&state.db, h.tenant.id, i.mailbox_id)
        .await
        .map_err(internal)?
        .filter(|m| m.state != "removing")
        .ok_or_else(|| AppError::not_found("mailbox"))?;
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let sealed = state
        .master_key
        .seal(&store::token_context(id), token.as_bytes())
        .map_err(internal)?;
    let hash = Sha256::digest(token.as_bytes());
    let op = Operation::ImportMail {
        domain: mailbox.fqdn.clone(),
        local: mailbox.local_part.clone(),
        import_id: id,
        url: format!("{agent_url}/api/v1/public/mail-imports/{id}/data"),
        size_bytes: u64::try_from(i.size_bytes).unwrap_or(0),
        sha256: i.sha256.clone(),
        token: None,
    };
    let payload = serde_json::to_value(&op).map_err(internal)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let queued = operations::enqueue_in(
        &mut tx,
        &NewOperation {
            node_id: h.tenant.node_id,
            kind: op.type_name(),
            tenant_id: Some(h.tenant.id),
            payload: &payload,
            idempotency_key: &format!("mail-import:{id}"),
            created_by: Some(who.account_id()),
            ttl_secs: OPERATION_TTL_SECS,
            max_attempts: 3,
        },
    )
    .await
    .map_err(internal)?;
    if !store::queue(&mut tx, id, &hash, &sealed, queued.operation().id)
        .await
        .map_err(internal)?
    {
        return Err(AppError::conflict(
            "not_uploading",
            "This import takes no more data.",
        ));
    }
    tx.commit().await.map_err(internal)?;
    audit(
        &state,
        "mailbox.import_queued",
        &who,
        Some(h.tenant.id),
        "mail_import",
        id,
    )
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(view_of(&state, owned(&state, h.tenant.id, id).await?).await?),
    ))
}

/// Whether `given` is the token whose SHA-256 is `wanted` (in constant time).
fn token_matches(given: &str, wanted: &[u8]) -> bool {
    let given = Sha256::digest(given.as_bytes());
    given.len() == wanted.len()
        && given
            .iter()
            .zip(wanted)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// The node fetches the archive (`Authorization: Bearer <token>`; ranges work).
pub async fn download(
    State(state): State<MailState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    request: Request,
) -> Result<Response, AppError> {
    let denied = || AppError::authentication_failed("bad_token", "This download is not allowed.");
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(denied)?;
    let wanted = store::download_token_hash(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(denied)?;
    if !token_matches(given, &wanted) {
        return Err(denied());
    }
    let Ok(served) = tower_http::services::ServeFile::new(spool_path(&state.spool_dir, id))
        .oneshot(request)
        .await;
    let mut response = served.map(Body::new);
    response.headers_mut().insert(
        header::CONTENT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_compared_by_hash() {
        let wanted = Sha256::digest(b"abc");
        assert!(token_matches("abc", &wanted));
        assert!(!token_matches("abd", &wanted));
        assert!(!token_matches("abc", &wanted[..10]));
    }
}
