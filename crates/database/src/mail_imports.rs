//! The `mail_imports` table: a mailbox's old mail on its way to the node.
//!
//! The queries are plain (not checked at build time), so this table needs no offline cache.

use sqlx::{PgPool, Row as _, postgres::PgRow, types::Uuid};

/// A mail import.
#[derive(Debug, Clone)]
pub struct MailImport {
    /// Id.
    pub id: Uuid,
    /// The tenant.
    pub tenant_id: Uuid,
    /// The mailbox.
    pub mailbox_id: Uuid,
    /// `uploading`, `queued`, `cancelled` or `failed`.
    pub status: String,
    /// The archive's size.
    pub size_bytes: i64,
    /// Bytes received.
    pub received_bytes: i64,
    /// The chunk expected next.
    pub next_chunk: i32,
    /// The archive's SHA-256.
    pub sha256: String,
    /// The node's operation, once queued.
    pub operation_id: Option<Uuid>,
    /// Why it failed before reaching the node.
    pub error: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
}

const COLUMNS: &str = "id, tenant_id, mailbox_id, status, size_bytes, received_bytes, next_chunk, \
    sha256, operation_id, error, extract(epoch FROM created_at)::bigint AS created_at";

fn row(r: &PgRow) -> Result<MailImport, sqlx::Error> {
    Ok(MailImport {
        id: r.try_get("id")?,
        tenant_id: r.try_get("tenant_id")?,
        mailbox_id: r.try_get("mailbox_id")?,
        status: r.try_get("status")?,
        size_bytes: r.try_get("size_bytes")?,
        received_bytes: r.try_get("received_bytes")?,
        next_chunk: r.try_get("next_chunk")?,
        sha256: r.try_get("sha256")?,
        operation_id: r.try_get("operation_id")?,
        error: r.try_get("error")?,
        created_at: r.try_get("created_at")?,
    })
}

/// The context the download token is sealed under.
#[must_use]
pub fn token_context(id: Uuid) -> Vec<u8> {
    format!("mail_import_token:{id}").into_bytes()
}

/// Starts an import.
///
/// # Errors
/// Database errors.
pub async fn start(
    pool: &PgPool,
    tenant_id: Uuid,
    mailbox_id: Uuid,
    size_bytes: i64,
    sha256: &str,
) -> Result<MailImport, sqlx::Error> {
    let sql = format!(
        "INSERT INTO mail_imports (tenant_id, mailbox_id, size_bytes, sha256)
         VALUES ($1, $2, $3, $4) RETURNING {COLUMNS}"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(tenant_id)
        .bind(mailbox_id)
        .bind(size_bytes)
        .bind(sha256)
        .fetch_one(pool)
        .await?;
    row(&r)
}

/// One import of a tenant.
///
/// # Errors
/// Database errors.
pub async fn get(
    pool: &PgPool,
    tenant_id: Uuid,
    id: Uuid,
) -> Result<Option<MailImport>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM mail_imports WHERE id = $1 AND tenant_id = $2");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(tenant_id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

/// Records a written chunk, when it is the one expected.
///
/// # Errors
/// Database errors.
pub async fn chunk_written(
    pool: &PgPool,
    id: Uuid,
    index: i32,
    new_total: i64,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE mail_imports SET received_bytes = $3, next_chunk = next_chunk + 1, updated_at = now()
         WHERE id = $1 AND status = 'uploading' AND next_chunk = $2 AND $3 <= size_bytes",
    )
    .bind(id)
    .bind(index)
    .bind(new_total)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The upload is whole and checked: keeps the token and the node's operation.
///
/// # Errors
/// Database errors.
pub async fn queue(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
    token_hash: &[u8],
    sealed_token: &[u8],
    operation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE mail_imports SET status = 'queued', token_hash = $2, sealed_token = $3,
                                 operation_id = $4, updated_at = now()
         WHERE id = $1 AND status = 'uploading'",
    )
    .bind(id)
    .bind(token_hash)
    .bind(sealed_token)
    .bind(operation_id)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Ends an import before the node has it (`cancelled`, `failed`).
///
/// # Errors
/// Database errors.
pub async fn end(
    pool: &PgPool,
    id: Uuid,
    status: &str,
    error: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE mail_imports SET status = $2, error = left($3, 500), token_hash = NULL,
                                 sealed_token = NULL, updated_at = now()
         WHERE id = $1 AND status IN ('uploading', 'queued')",
    )
    .bind(id)
    .bind(status)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Forgets the token once the node's work has ended.
///
/// # Errors
/// Database errors.
pub async fn forget_token(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mail_imports SET token_hash = NULL, sealed_token = NULL WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The token hash the node's download must match, while the node may fetch.
///
/// # Errors
/// Database errors.
pub async fn download_token_hash(pool: &PgPool, id: Uuid) -> Result<Option<Vec<u8>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT i.token_hash FROM mail_imports i
         LEFT JOIN operations o ON o.id = i.operation_id
         WHERE i.id = $1 AND i.status = 'queued' AND i.token_hash IS NOT NULL
           AND (o.id IS NULL OR o.status NOT IN ('succeeded', 'failed'))",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(Option::flatten)
}

/// The sealed token, for the frame that goes to the node.
///
/// # Errors
/// Database errors.
pub async fn sealed_token_of(pool: &PgPool, id: Uuid) -> Result<Option<Vec<u8>>, sqlx::Error> {
    sqlx::query_scalar("SELECT sealed_token FROM mail_imports WHERE id = $1 AND status = 'queued'")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map(Option::flatten)
}
