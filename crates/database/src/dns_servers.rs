//! The DNS cluster (T21.06): more DNS servers the panel pushes every zone to, what each one has
//! of each zone, and the zones to remove from each.

use sqlx::{PgConnection, PgPool, types::Uuid};

/// What a server's API key is sealed to.
#[must_use]
pub fn key_context(server_id: Uuid) -> Vec<u8> {
    format!("dns_server:{server_id}").into_bytes()
}

/// A DNS server of the cluster, without its key.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Server {
    /// Id.
    pub id: Uuid,
    /// Its name in the panel.
    pub name: String,
    /// The name server's own name, shown only.
    pub hostname: Option<String>,
    /// Where its PowerDNS API is (`http://192.0.2.10:8081`).
    pub api_url: String,
    /// PowerDNS's server id (`localhost`).
    pub server_id: String,
    /// `primary` or `secondary`, shown only.
    pub role: String,
    /// Whether zones are pushed to it.
    pub enabled: bool,
    /// Why it is off: `admin` or `failures`.
    pub disabled_reason: Option<String>,
    /// Failures in a row that turn it off; `None`: never.
    pub failure_limit: Option<i32>,
    /// Failures in a row now.
    pub failures: i32,
    /// The last health check; `None` before the first.
    pub healthy: Option<bool>,
    /// Its software and version.
    pub version: Option<String>,
    /// How long the last health check took.
    pub latency_ms: Option<i32>,
    /// The last failure.
    pub last_error: Option<String>,
    /// When it was last checked (Unix seconds).
    pub checked_at: Option<i64>,
    /// When it was added (Unix seconds).
    pub created_at: i64,
    /// Zones it has the latest of.
    pub zones_synced: i64,
    /// Zones it does not have the latest of.
    pub zones_behind: i64,
    /// Zones it refused.
    pub zones_failed: i64,
    /// When a zone was last pushed to it (Unix seconds).
    pub last_sync_at: Option<i64>,
}

/// A query of servers: the columns of [`Server`] and `$tail`.
macro_rules! servers_query {
    ($tail:literal) => {
        concat!(
            "SELECT s.id, s.name, s.hostname, s.api_url, s.server_id, s.role, s.enabled,
    s.disabled_reason, s.failure_limit, s.failures, s.healthy, s.version, s.latency_ms,
    s.last_error, extract(epoch FROM s.checked_at)::bigint AS checked_at,
    extract(epoch FROM s.created_at)::bigint AS created_at,
    (SELECT count(*) FROM dns_server_zones sz JOIN dns_zones z ON z.id = sz.zone_id
      WHERE sz.server_id = s.id AND sz.status = 'active' AND sz.revision = z.revision) AS zones_synced,
    (SELECT count(*) FROM dns_zones z WHERE NOT EXISTS (
        SELECT 1 FROM dns_server_zones sz
        WHERE sz.server_id = s.id AND sz.zone_id = z.id AND sz.status = 'active'
          AND sz.revision = z.revision)) AS zones_behind,
    (SELECT count(*) FROM dns_server_zones sz
      WHERE sz.server_id = s.id AND sz.status = 'error') AS zones_failed,
    (SELECT extract(epoch FROM max(sz.changed_at))::bigint FROM dns_server_zones sz
      WHERE sz.server_id = s.id AND sz.status = 'active') AS last_sync_at
             FROM dns_servers s ",
            $tail
        )
    };
}

/// Whether the cluster is on.
///
/// # Errors
/// Database errors.
pub async fn cluster_enabled(pool: &PgPool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT enabled FROM dns_cluster")
        .fetch_optional(pool)
        .await
        .map(|on| on.unwrap_or(false))
}

/// Turns the cluster on or off.
///
/// # Errors
/// Database errors.
pub async fn set_cluster_enabled(conn: &mut PgConnection, on: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO dns_cluster (singleton, enabled) VALUES (true, $1)
         ON CONFLICT (singleton) DO UPDATE SET enabled = $1, updated_at = now()",
    )
    .bind(on)
    .execute(conn)
    .await?;
    Ok(())
}

/// Every server, by name.
///
/// # Errors
/// Database errors.
pub async fn list(pool: &PgPool) -> Result<Vec<Server>, sqlx::Error> {
    sqlx::query_as(servers_query!("ORDER BY lower(s.name)"))
        .fetch_all(pool)
        .await
}

/// One server.
///
/// # Errors
/// Database errors.
pub async fn get(pool: &PgPool, id: Uuid) -> Result<Option<Server>, sqlx::Error> {
    sqlx::query_as(servers_query!("WHERE s.id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// How many zones the panel has.
///
/// # Errors
/// Database errors.
pub async fn zone_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM dns_zones")
        .fetch_one(pool)
        .await
}

/// A server's sealed API key.
///
/// # Errors
/// Database errors.
pub async fn sealed_key(pool: &PgPool, id: Uuid) -> Result<Option<Vec<u8>>, sqlx::Error> {
    sqlx::query_scalar("SELECT api_key_enc FROM dns_servers WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// A new server.
#[derive(Debug, Clone)]
pub struct NewServer<'a> {
    /// Its id (the key is sealed to it).
    pub id: Uuid,
    /// Name.
    pub name: &'a str,
    /// The name server's own name.
    pub hostname: Option<&'a str>,
    /// API address.
    pub api_url: &'a str,
    /// PowerDNS's server id.
    pub server_id: &'a str,
    /// The sealed API key.
    pub api_key_enc: &'a [u8],
    /// `primary` or `secondary`.
    pub role: &'a str,
    /// Whether zones are pushed to it.
    pub enabled: bool,
    /// Failures in a row that turn it off; `None`: never.
    pub failure_limit: Option<i32>,
    /// What the connection check read.
    pub version: &'a str,
    /// How long the check took.
    pub latency_ms: i32,
}

/// Why a server could not be saved.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// Another server has the name.
    #[error("the name is taken")]
    NameTaken,
    /// Another server has the address.
    #[error("the address is taken")]
    UrlTaken,
    /// The database.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

fn write_error(err: sqlx::Error) -> WriteError {
    match err.as_database_error().and_then(|e| e.constraint()) {
        Some("dns_servers_name_key") => WriteError::NameTaken,
        Some("dns_servers_api_key") => WriteError::UrlTaken,
        _ => WriteError::Database(err),
    }
}

/// Adds a server, healthy as the check found it.
///
/// # Errors
/// [`WriteError`].
pub async fn insert(conn: &mut PgConnection, s: &NewServer<'_>) -> Result<(), WriteError> {
    sqlx::query(
        "INSERT INTO dns_servers (id, name, hostname, api_url, server_id, api_key_enc, role,
             enabled, disabled_reason, failure_limit, healthy, version, latency_ms, checked_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, CASE WHEN $8 THEN NULL ELSE 'admin' END, $9,
             true, $10, $11, now())",
    )
    .bind(s.id)
    .bind(s.name)
    .bind(s.hostname)
    .bind(s.api_url)
    .bind(s.server_id)
    .bind(s.api_key_enc)
    .bind(s.role)
    .bind(s.enabled)
    .bind(s.failure_limit)
    .bind(s.version)
    .bind(s.latency_ms)
    .execute(conn)
    .await
    .map_err(write_error)?;
    Ok(())
}

/// What to change of a server; `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct Changes<'a> {
    /// Name.
    pub name: Option<&'a str>,
    /// The name server's own name (`Some(None)` clears it).
    pub hostname: Option<Option<&'a str>>,
    /// API address.
    pub api_url: Option<&'a str>,
    /// PowerDNS's server id.
    pub server_id: Option<&'a str>,
    /// A new sealed API key.
    pub api_key_enc: Option<&'a [u8]>,
    /// `primary` or `secondary`.
    pub role: Option<&'a str>,
    /// On or off; turning it on clears the failures.
    pub enabled: Option<bool>,
    /// Failures in a row that turn it off (`Some(None)`: never).
    pub failure_limit: Option<Option<i32>>,
}

/// Changes a server. Returns whether it exists.
///
/// # Errors
/// [`WriteError`].
pub async fn update(
    conn: &mut PgConnection,
    id: Uuid,
    c: &Changes<'_>,
) -> Result<bool, WriteError> {
    let done = sqlx::query(
        "UPDATE dns_servers SET
             name = coalesce($2, name),
             hostname = CASE WHEN $3 THEN $4 ELSE hostname END,
             api_url = coalesce($5, api_url),
             server_id = coalesce($6, server_id),
             api_key_enc = coalesce($7, api_key_enc),
             role = coalesce($8, role),
             enabled = coalesce($9, enabled),
             disabled_reason = CASE WHEN $9 IS NULL THEN disabled_reason
                                    WHEN $9 THEN NULL ELSE 'admin' END,
             failures = CASE WHEN $9 THEN 0 ELSE failures END,
             failure_limit = CASE WHEN $10 THEN $11 ELSE failure_limit END
         WHERE id = $1",
    )
    .bind(id)
    .bind(c.name)
    .bind(c.hostname.is_some())
    .bind(c.hostname.flatten())
    .bind(c.api_url)
    .bind(c.server_id)
    .bind(c.api_key_enc)
    .bind(c.role)
    .bind(c.enabled)
    .bind(c.failure_limit.is_some())
    .bind(c.failure_limit.flatten())
    .execute(conn)
    .await
    .map_err(write_error)?;
    Ok(done.rows_affected() == 1)
}

/// Removes a server and what the panel knows of its zones. Returns its name if it existed.
///
/// # Errors
/// Database errors.
pub async fn delete(conn: &mut PgConnection, id: Uuid) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("DELETE FROM dns_servers WHERE id = $1 RETURNING name")
        .bind(id)
        .fetch_optional(conn)
        .await
}

/// The enabled servers with their sealed keys.
///
/// # Errors
/// Database errors.
pub async fn enabled_with_keys(pool: &PgPool) -> Result<Vec<(Server, Vec<u8>)>, sqlx::Error> {
    let servers = list(pool).await?;
    let mut out = Vec::new();
    for s in servers.into_iter().filter(|s| s.enabled) {
        if let Some(key) = sealed_key(pool, s.id).await? {
            out.push((s, key));
        }
    }
    Ok(out)
}

/// A zone to push to a server.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ClusterZone {
    /// The zone's id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// Its revision now.
    pub revision: i64,
}

/// Zones a server does not have the latest of: never pushed, changed since, or pushed with other
/// name servers. A zone the server refused at this revision waits `retry_secs`.
///
/// # Errors
/// Database errors.
pub async fn zones_behind(
    pool: &PgPool,
    server_id: Uuid,
    ns_digest: &str,
    retry_secs: i32,
    limit: i64,
) -> Result<Vec<ClusterZone>, sqlx::Error> {
    sqlx::query_as(
        "SELECT z.id, z.name, z.revision FROM dns_zones z
         LEFT JOIN dns_server_zones sz ON sz.zone_id = z.id AND sz.server_id = $1
         WHERE (sz.zone_id IS NULL OR sz.status <> 'active' OR sz.revision IS DISTINCT FROM z.revision
                OR sz.ns_digest IS DISTINCT FROM $2)
           AND NOT coalesce(sz.status = 'error' AND sz.tried_revision = z.revision
                    AND sz.changed_at > now() - make_interval(secs => $3::float8), false)
         ORDER BY sz.zone_id IS NOT NULL, z.name
         LIMIT $4",
    )
    .bind(server_id)
    .bind(ns_digest)
    .bind(retry_secs)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Records that a server has a zone at `revision`, and that the server answers.
///
/// # Errors
/// Database errors.
pub async fn zone_pushed(
    pool: &PgPool,
    server_id: Uuid,
    zone_id: Uuid,
    revision: i64,
    ns_digest: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO dns_server_zones (server_id, zone_id, revision, ns_digest, status)
         VALUES ($1, $2, $3, $4, 'active')
         ON CONFLICT (server_id, zone_id) DO UPDATE SET revision = $3, ns_digest = $4,
             status = 'active', tried_revision = NULL, last_error = NULL, changed_at = now()",
    )
    .bind(server_id)
    .bind(zone_id)
    .bind(revision)
    .bind(ns_digest)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE dns_servers SET failures = 0 WHERE id = $1 AND failures <> 0")
        .bind(server_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Records that a push of a zone failed: `pending` when the server could not be reached (tried
/// again on the next pass), `error` when it refused the data.
///
/// # Errors
/// Database errors.
pub async fn zone_failed(
    pool: &PgPool,
    server_id: Uuid,
    zone_id: Uuid,
    revision: i64,
    refused: bool,
    error: &str,
) -> Result<(), sqlx::Error> {
    let status = if refused { "error" } else { "pending" };
    sqlx::query(
        "INSERT INTO dns_server_zones (server_id, zone_id, status, tried_revision, last_error)
         VALUES ($1, $2, $3, $4, left($5, 1000))
         ON CONFLICT (server_id, zone_id) DO UPDATE SET status = $3, tried_revision = $4,
             last_error = left($5, 1000), changed_at = now()",
    )
    .bind(server_id)
    .bind(zone_id)
    .bind(status)
    .bind(revision)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// Marks zones to be pushed to a server again (or to every server when `server_id` is `None`).
/// Returns how many there were.
///
/// # Errors
/// Database errors.
pub async fn mark_behind(
    conn: &mut PgConnection,
    server_id: Option<Uuid>,
    zone_ids: &[Uuid],
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE dns_server_zones SET status = 'pending', revision = NULL, tried_revision = NULL,
             changed_at = now()
         WHERE ($1::uuid IS NULL OR server_id = $1) AND zone_id = ANY($2)",
    )
    .bind(server_id)
    .bind(zone_ids)
    .execute(conn)
    .await?;
    Ok(done.rows_affected())
}

/// What a failure did to a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failed {
    /// It was healthy before (or not checked yet).
    pub was_healthy: bool,
    /// It was turned off now because of too many failures in a row.
    pub disabled: bool,
}

/// Counts a failure of a server (a health check or a push it could not take): it is unhealthy,
/// and turned off when the failures in a row reach its limit. `None` if it is gone.
///
/// # Errors
/// Database errors.
pub async fn server_failed(
    pool: &PgPool,
    id: Uuid,
    error: &str,
) -> Result<Option<Failed>, sqlx::Error> {
    let row: Option<(Option<bool>, bool, bool)> = sqlx::query_as(
        "WITH before AS (SELECT healthy, enabled FROM dns_servers WHERE id = $1 FOR UPDATE)
         UPDATE dns_servers s SET
             failures = s.failures + 1,
             healthy = false,
             last_error = left($2, 1000),
             checked_at = now(),
             enabled = s.enabled AND NOT (s.failure_limit IS NOT NULL AND s.failures + 1 >= s.failure_limit),
             disabled_reason = CASE
                 WHEN s.enabled AND s.failure_limit IS NOT NULL AND s.failures + 1 >= s.failure_limit
                 THEN 'failures' ELSE s.disabled_reason END
         FROM before
         WHERE s.id = $1
         RETURNING before.healthy, before.enabled, s.enabled",
    )
    .bind(id)
    .bind(error)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(healthy, was_on, on)| Failed {
        was_healthy: healthy != Some(false),
        disabled: was_on && !on,
    }))
}

/// Records a health check that worked (the failures in a row start again). Returns whether it
/// was unhealthy before.
///
/// # Errors
/// Database errors.
pub async fn server_healthy(
    pool: &PgPool,
    id: Uuid,
    version: &str,
    latency_ms: i32,
) -> Result<bool, sqlx::Error> {
    let before: Option<Option<bool>> = sqlx::query_scalar(
        "WITH before AS (SELECT healthy FROM dns_servers WHERE id = $1 FOR UPDATE)
         UPDATE dns_servers s SET healthy = true, version = left($2, 200), latency_ms = $3,
             checked_at = now(), last_error = NULL, failures = 0
         FROM before WHERE s.id = $1
         RETURNING before.healthy",
    )
    .bind(id)
    .bind(version)
    .bind(latency_ms)
    .fetch_optional(pool)
    .await?;
    Ok(before.flatten() == Some(false))
}

/// Zone names to remove from a server.
///
/// # Errors
/// Database errors.
pub async fn removals(
    pool: &PgPool,
    server_id: Uuid,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT name FROM dns_server_removals WHERE server_id = $1 ORDER BY queued_at LIMIT $2",
    )
    .bind(server_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// A removal is done (or is not needed: the zone exists again).
///
/// # Errors
/// Database errors.
pub async fn finish_removal(pool: &PgPool, server_id: Uuid, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM dns_server_removals WHERE server_id = $1 AND name = $2")
        .bind(server_id)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}

/// Tells the administrators a DNS server is down or was turned off (event `dns_server_down`).
///
/// # Errors
/// Database errors.
pub async fn announce_down(
    pool: &PgPool,
    id: Uuid,
    name: &str,
    error: &str,
    disabled: bool,
) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    crate::outbox::publish(
        &mut conn,
        "dns_server_down",
        &serde_json::json!({
            "type": "dns_server_down",
            "server_id": id.to_string(),
            "name": name,
            "error": error.chars().take(300).collect::<String>(),
            "disabled": disabled,
        }),
    )
    .await?;
    Ok(())
}

/// Records the serial a server reported for a zone right after a push.
///
/// # Errors
/// Database errors.
pub async fn record_serial(
    pool: &PgPool,
    server_id: Uuid,
    zone_id: Uuid,
    serial: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE dns_server_zones SET serial = $3 WHERE server_id = $1 AND zone_id = $2")
        .bind(server_id)
        .bind(zone_id)
        .bind(serial)
        .execute(pool)
        .await?;
    Ok(())
}

/// What the panel knows of one zone on one server.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ZoneOnServer {
    /// The zone.
    pub zone_id: Uuid,
    /// The server.
    pub server_id: Uuid,
    /// `pending`, `active` or `error`.
    pub status: String,
    /// The server has the zone's latest revision.
    pub current: bool,
    /// The serial it reported after the last push.
    pub serial: Option<i64>,
    /// The last failure there.
    pub last_error: Option<String>,
}

/// What the panel knows of every zone on every server.
///
/// # Errors
/// Database errors.
pub async fn zones_on_servers(pool: &PgPool) -> Result<Vec<ZoneOnServer>, sqlx::Error> {
    sqlx::query_as(
        "SELECT sz.zone_id, sz.server_id, sz.status,
                (sz.status = 'active' AND sz.revision IS NOT DISTINCT FROM z.revision) AS current,
                sz.serial, sz.last_error
         FROM dns_server_zones sz JOIN dns_zones z ON z.id = sz.zone_id",
    )
    .fetch_all(pool)
    .await
}

/// A zone of the panel, for the cluster's view.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PanelZone {
    /// Id.
    pub id: Uuid,
    /// Name.
    pub name: String,
}

/// The panel's zones whose name contains `q` (every zone without), by name.
///
/// # Errors
/// Database errors.
pub async fn panel_zones(pool: &PgPool, q: Option<&str>) -> Result<Vec<PanelZone>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, name FROM dns_zones
         WHERE $1::text IS NULL OR strpos(name, lower($1)) > 0
         ORDER BY name",
    )
    .bind(q)
    .fetch_all(pool)
    .await
}
