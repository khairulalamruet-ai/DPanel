//! Databases, database users and grants of an account (T07.06).

use sqlx::{PgConnection, PgPool, types::Uuid};

/// A database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Db {
    /// Id.
    pub id: Uuid,
    /// The account it belongs to.
    pub tenant_id: Uuid,
    /// The whole name.
    pub name: String,
    /// `pending`, `ready`, `failed` or `deleting`.
    pub status: String,
    /// The server it lives on: `mysql` or `postgres`.
    pub engine: String,
    /// Size, as last measured (bytes).
    pub size_bytes: i64,
    /// When it was measured (Unix seconds).
    pub size_checked_at: Option<i64>,
}

/// A database user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbUser {
    /// Id.
    pub id: Uuid,
    /// The account it belongs to.
    pub tenant_id: Uuid,
    /// The whole name.
    pub name: String,
    /// `pending`, `ready`, `failed` or `deleting`.
    pub status: String,
    /// The server it lives on: `mysql` or `postgres`.
    pub engine: String,
}

/// A user's access to a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// The database.
    pub database_id: Uuid,
    /// The user.
    pub user_id: Uuid,
    /// `read_only`, `read_write` or `all`.
    pub access: String,
}

/// Why a name was refused.
#[derive(Debug, thiserror::Error)]
pub enum AddError {
    /// Someone (any account) has the name.
    #[error("the name is taken")]
    Taken,
    /// Any other database error.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

fn taken(err: sqlx::Error) -> AddError {
    match err.as_database_error().and_then(|e| e.constraint()) {
        Some("databases_name_key" | "db_users_name_key") => AddError::Taken,
        _ => AddError::Database(err),
    }
}

/// An account's databases, by name.
///
/// # Errors
/// Database errors.
pub async fn list(pool: &PgPool, tenant_id: Uuid) -> Result<Vec<Db>, sqlx::Error> {
    sqlx::query_as!(
        Db,
        r#"SELECT id, tenant_id, name, status, engine, size_bytes,
                  extract(epoch FROM size_checked_at)::bigint AS size_checked_at
           FROM databases WHERE tenant_id = $1 ORDER BY name"#,
        tenant_id,
    )
    .fetch_all(pool)
    .await
}

/// One of an account's databases.
///
/// # Errors
/// Database errors.
pub async fn get(pool: &PgPool, tenant_id: Uuid, id: Uuid) -> Result<Option<Db>, sqlx::Error> {
    sqlx::query_as!(
        Db,
        r#"SELECT id, tenant_id, name, status, engine, size_bytes,
                  extract(epoch FROM size_checked_at)::bigint AS size_checked_at
           FROM databases WHERE tenant_id = $1 AND id = $2"#,
        tenant_id,
        id,
    )
    .fetch_optional(pool)
    .await
}

/// How many databases an account has (the ones being removed do not count).
///
/// # Errors
/// Database errors.
pub async fn count(conn: &mut PgConnection, tenant_id: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM databases WHERE tenant_id = $1 AND status <> 'deleting'"#,
        tenant_id,
    )
    .fetch_one(conn)
    .await
}

/// Adds a database (`pending`).
///
/// # Errors
/// [`AddError`].
pub async fn create(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    name: &str,
    engine: &str,
) -> Result<Db, AddError> {
    sqlx::query_as!(
        Db,
        r#"INSERT INTO databases (tenant_id, name, engine) VALUES ($1, $2, $3)
           RETURNING id, tenant_id, name, status, engine, size_bytes,
                     extract(epoch FROM size_checked_at)::bigint AS size_checked_at"#,
        tenant_id,
        name,
        engine,
    )
    .fetch_one(conn)
    .await
    .map_err(taken)
}

/// Marks a database as being removed. Returns whether it was there and not already so.
///
/// # Errors
/// Database errors.
pub async fn mark_deleting(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    id: Uuid,
) -> Result<Option<Db>, sqlx::Error> {
    sqlx::query_as!(
        Db,
        r#"UPDATE databases SET status = 'deleting'
           WHERE tenant_id = $1 AND id = $2 AND status <> 'deleting'
           RETURNING id, tenant_id, name, status, engine, size_bytes,
                     extract(epoch FROM size_checked_at)::bigint AS size_checked_at"#,
        tenant_id,
        id,
    )
    .fetch_optional(conn)
    .await
}

/// An account's database users, by name.
///
/// # Errors
/// Database errors.
pub async fn users(pool: &PgPool, tenant_id: Uuid) -> Result<Vec<DbUser>, sqlx::Error> {
    sqlx::query_as!(
        DbUser,
        "SELECT id, tenant_id, name, status, engine FROM db_users WHERE tenant_id = $1 ORDER BY name",
        tenant_id,
    )
    .fetch_all(pool)
    .await
}

/// One of an account's database users.
///
/// # Errors
/// Database errors.
pub async fn user(pool: &PgPool, tenant_id: Uuid, id: Uuid) -> Result<Option<DbUser>, sqlx::Error> {
    sqlx::query_as!(
        DbUser,
        "SELECT id, tenant_id, name, status, engine FROM db_users WHERE tenant_id = $1 AND id = $2",
        tenant_id,
        id,
    )
    .fetch_optional(pool)
    .await
}

/// How many database users an account has (the ones being removed do not count).
///
/// # Errors
/// Database errors.
pub async fn count_users(conn: &mut PgConnection, tenant_id: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM db_users WHERE tenant_id = $1 AND status <> 'deleting'"#,
        tenant_id,
    )
    .fetch_one(conn)
    .await
}

/// Adds a database user (`pending`).
///
/// # Errors
/// [`AddError`].
pub async fn create_user(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    name: &str,
    engine: &str,
) -> Result<DbUser, AddError> {
    sqlx::query_as!(
        DbUser,
        "INSERT INTO db_users (tenant_id, name, engine) VALUES ($1, $2, $3)
         RETURNING id, tenant_id, name, status, engine",
        tenant_id,
        name,
        engine,
    )
    .fetch_one(conn)
    .await
    .map_err(taken)
}

/// Marks a database user as being removed.
///
/// # Errors
/// Database errors.
pub async fn mark_user_deleting(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    id: Uuid,
) -> Result<Option<DbUser>, sqlx::Error> {
    sqlx::query_as!(
        DbUser,
        "UPDATE db_users SET status = 'deleting'
         WHERE tenant_id = $1 AND id = $2 AND status <> 'deleting'
         RETURNING id, tenant_id, name, status, engine",
        tenant_id,
        id,
    )
    .fetch_optional(conn)
    .await
}

/// Keeps a user's sealed password until the node has it.
///
/// # Errors
/// Database errors.
pub async fn keep_password(
    conn: &mut PgConnection,
    user_id: Uuid,
    sealed: &[u8],
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO db_user_passwords (user_id, sealed) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE SET sealed = EXCLUDED.sealed, created_at = now()",
        user_id,
        sealed,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// The sealed password waiting for the user called `name`, with the user's id
/// (what it was sealed for).
///
/// # Errors
/// Database errors.
pub async fn sealed_password_of(
    pool: &PgPool,
    name: &str,
) -> Result<Option<(Uuid, Vec<u8>)>, sqlx::Error> {
    let row = sqlx::query!(
        "SELECT p.user_id, p.sealed FROM db_user_passwords p
         JOIN db_users u ON u.id = p.user_id WHERE u.name = $1",
        name,
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| (r.user_id, r.sealed)))
}

/// What a sealed password is sealed to: that user and nothing else.
#[must_use]
pub fn password_context(user_id: Uuid) -> Vec<u8> {
    format!("db-user-password:{user_id}").into_bytes()
}

/// All the grants of an account.
///
/// # Errors
/// Database errors.
pub async fn grants(pool: &PgPool, tenant_id: Uuid) -> Result<Vec<Grant>, sqlx::Error> {
    sqlx::query_as!(
        Grant,
        "SELECT database_id, user_id, access FROM db_grants WHERE tenant_id = $1",
        tenant_id,
    )
    .fetch_all(pool)
    .await
}

/// Gives a user an access level in a database (replacing the one it had).
///
/// # Errors
/// Database errors (a database or user of another account is refused by the table).
pub async fn set_grant(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    database_id: Uuid,
    user_id: Uuid,
    access: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO db_grants (tenant_id, database_id, user_id, access) VALUES ($1, $2, $3, $4)
         ON CONFLICT (database_id, user_id) DO UPDATE SET access = EXCLUDED.access",
        tenant_id,
        database_id,
        user_id,
        access,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Takes a grant away. Returns whether there was one.
///
/// # Errors
/// Database errors.
pub async fn remove_grant(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    database_id: Uuid,
    user_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query!(
        "DELETE FROM db_grants WHERE tenant_id = $1 AND database_id = $2 AND user_id = $3",
        tenant_id,
        database_id,
        user_id,
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The remote addresses of a user.
///
/// # Errors
/// Database errors.
pub async fn remote_hosts(pool: &PgPool, user_id: Uuid) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar!(
        "SELECT cidr FROM db_remote_hosts WHERE user_id = $1 ORDER BY cidr",
        user_id,
    )
    .fetch_all(pool)
    .await
}

/// Replaces a user's remote addresses.
///
/// # Errors
/// Database errors.
pub async fn set_remote_hosts(
    conn: &mut PgConnection,
    user_id: Uuid,
    cidrs: &[String],
) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM db_remote_hosts WHERE user_id = $1", user_id)
        .execute(&mut *conn)
        .await?;
    for cidr in cidrs {
        sqlx::query!(
            "INSERT INTO db_remote_hosts (user_id, cidr) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            user_id,
            cidr,
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Keeps the sizes a node measured (by database name, only for the databases of
/// accounts on that node). Returns how many were updated.
///
/// # Errors
/// Database errors.
pub async fn record_sizes(
    conn: &mut PgConnection,
    node_id: Uuid,
    sizes: &[(String, i64, Option<i64>)],
) -> Result<u64, sqlx::Error> {
    let mut updated = 0;
    for (name, bytes, tables) in sizes {
        // (How many tables: kept as it was when the node did not count them.)
        let done = sqlx::query(
            "UPDATE databases d SET size_bytes = $3, size_checked_at = now(),
                    table_count = COALESCE($4, d.table_count)
             FROM tenants t
             WHERE d.tenant_id = t.id AND t.node_id = $1 AND d.name = $2",
        )
        .bind(node_id)
        .bind(name)
        .bind((*bytes).max(0))
        .bind(tables.map(|t| i32::try_from(t.max(0)).unwrap_or(i32::MAX)))
        .execute(&mut *conn)
        .await?;
        updated += done.rows_affected();
    }
    Ok(updated)
}

/// Whether any account on the node has a database on this kind of server.
///
/// # Errors
/// Database errors.
pub async fn node_has_databases(
    pool: &PgPool,
    node_id: Uuid,
    engine: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM databases d JOIN tenants t ON t.id = d.tenant_id
                          WHERE t.node_id = $1 AND d.engine = $2) AS "has!""#,
        node_id,
        engine,
    )
    .fetch_one(pool)
    .await
}

/// Every remote address of every database user of the accounts on a node: what the
/// node's packet filter has to let through to the server's public port.
///
/// # Errors
/// Database errors.
pub async fn remote_union(
    conn: &mut PgConnection,
    node_id: Uuid,
    engine: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT DISTINCT h.cidr AS "cidr!"
           FROM db_remote_hosts h
           JOIN db_users u ON u.id = h.user_id
           JOIN tenants t ON t.id = u.tenant_id
           WHERE t.node_id = $1 AND u.engine = $2 AND u.status <> 'deleting'
           ORDER BY 1"#,
        node_id,
        engine,
    )
    .fetch_all(conn)
    .await
}

/// One node's databases, for the administrator's overview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeOverview {
    /// The node.
    pub node_id: Uuid,
    /// Its name.
    pub node: String,
    /// Databases on it.
    pub databases: i64,
    /// Database users on it.
    pub users: i64,
    /// Total size of its databases, as last measured (bytes).
    pub size_bytes: i64,
    /// The oldest measurement among them (Unix seconds); none if some database was
    /// never measured or it has none.
    pub measured_at: Option<i64>,
}

/// Every node with its database figures (nodes without databases show zeros).
///
/// # Errors
/// Database errors.
pub async fn overview(pool: &PgPool) -> Result<Vec<NodeOverview>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT n.id AS node_id, n.name AS node,
                  COALESCE(d.databases, 0)::bigint AS "databases!",
                  COALESCE(u.users, 0)::bigint AS "users!",
                  COALESCE(d.size_bytes, 0)::bigint AS "size_bytes!",
                  d.measured_at
           FROM nodes n
           LEFT JOIN (
               SELECT t.node_id, count(*) AS databases, sum(db.size_bytes) AS size_bytes,
                      CASE WHEN bool_and(db.size_checked_at IS NOT NULL)
                           THEN extract(epoch FROM min(db.size_checked_at))::bigint END AS measured_at
               FROM databases db JOIN tenants t ON t.id = db.tenant_id
               GROUP BY t.node_id) d ON d.node_id = n.id
           LEFT JOIN (
               SELECT t.node_id, count(*) AS users
               FROM db_users du JOIN tenants t ON t.id = du.tenant_id
               GROUP BY t.node_id) u ON u.node_id = n.id
           ORDER BY n.name"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| NodeOverview {
            node_id: r.node_id,
            node: r.node,
            databases: r.databases,
            users: r.users,
            size_bytes: r.size_bytes,
            measured_at: r.measured_at,
        })
        .collect())
}

/// A database with whose it is and where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigDb {
    /// Id.
    pub id: Uuid,
    /// Whole name.
    pub name: String,
    /// `pending`, `ready`, `failed` or `deleting`.
    pub status: String,
    /// Size as last measured (bytes).
    pub size_bytes: i64,
    /// When it was measured (Unix seconds).
    pub size_checked_at: Option<i64>,
    /// The account's system name.
    pub tenant: String,
    /// The node.
    pub node_id: Uuid,
    /// The node's name.
    pub node: String,
}

/// The biggest databases first, optionally on one node.
///
/// # Errors
/// Database errors.
pub async fn biggest(
    pool: &PgPool,
    node_id: Option<Uuid>,
    limit: i64,
) -> Result<Vec<BigDb>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT db.id, db.name, db.status, db.size_bytes,
                  extract(epoch FROM db.size_checked_at)::bigint AS size_checked_at,
                  t.username AS tenant, n.id AS node_id, n.name AS node
           FROM databases db
           JOIN tenants t ON t.id = db.tenant_id
           JOIN nodes n ON n.id = t.node_id
           WHERE ($1::uuid IS NULL OR n.id = $1)
           ORDER BY db.size_bytes DESC, db.name
           LIMIT $2"#,
        node_id,
        limit,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| BigDb {
            id: r.id,
            name: r.name,
            status: r.status,
            size_bytes: r.size_bytes,
            size_checked_at: r.size_checked_at,
            tenant: r.tenant,
            node_id: r.node_id,
            node: r.node,
        })
        .collect())
}

/// The kind of server an account's database is on, by its whole name.
///
/// # Errors
/// Database errors.
pub async fn engine_of(
    pool: &PgPool,
    tenant_id: Uuid,
    name: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>(
        "SELECT engine FROM databases WHERE tenant_id = $1 AND name = $2",
    )
    .bind(tenant_id)
    .bind(name)
    .fetch_optional(pool)
    .await
}

/// A database of any account, for the administrator's list.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AnyDb {
    /// Id.
    pub id: Uuid,
    /// Whole name.
    pub name: String,
    /// `mysql` (MariaDB) or `postgres`.
    pub engine: String,
    /// `pending`, `ready`, `failed` or `deleting`.
    pub status: String,
    /// Size as last measured (bytes).
    pub size_bytes: i64,
    /// How many tables, as last counted.
    pub table_count: Option<i32>,
    /// The account.
    pub tenant_id: Uuid,
    /// The account's system name.
    pub tenant: String,
    /// The node's name.
    pub node: String,
}

/// The databases of every account on one kind of server, those whose name or account matches
/// `search` (any part, any case) when it is given; by name.
///
/// # Errors
/// Database errors.
pub async fn list_all(
    pool: &PgPool,
    engine: &str,
    search: Option<&str>,
    limit: i64,
) -> Result<Vec<AnyDb>, sqlx::Error> {
    sqlx::query_as(
        "SELECT db.id, db.name, db.engine, db.status, db.size_bytes, db.table_count,
                t.id AS tenant_id, t.username AS tenant, n.name AS node
         FROM databases db
         JOIN tenants t ON t.id = db.tenant_id
         JOIN nodes n ON n.id = t.node_id
         WHERE db.engine = $1
           AND ($2::text IS NULL
                OR strpos(lower(db.name), lower($2)) > 0
                OR strpos(lower(t.username), lower($2)) > 0)
         ORDER BY db.name
         LIMIT $3",
    )
    .bind(engine)
    .bind(search)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// How many databases, of how many accounts, how big, on one kind of server.
///
/// # Errors
/// Database errors.
pub async fn totals(pool: &PgPool, engine: &str) -> Result<(i64, i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT count(*), count(DISTINCT tenant_id), COALESCE(sum(size_bytes), 0)::bigint
         FROM databases WHERE engine = $1",
    )
    .bind(engine)
    .fetch_one(pool)
    .await
}

/// A marketplace software an account runs (MongoDB, Redis, ...: a container of the account).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MarketplaceInstall {
    /// The marketplace entry (`mongodb`).
    pub slug: String,
    /// The application's id.
    pub id: Uuid,
    /// Its name in the account.
    pub name: String,
    /// `pending`, `ready`, `failed` or `removing`.
    pub status: String,
    /// The marketplace's version it runs.
    pub version: String,
    /// Memory limit (MiB).
    pub memory_mb: i32,
    /// The account.
    pub tenant_id: Uuid,
    /// The account's system name.
    pub tenant: String,
    /// The node's name.
    pub node: String,
}

/// Every marketplace software the accounts run, by account.
///
/// # Errors
/// Database errors.
pub async fn marketplace_installs(pool: &PgPool) -> Result<Vec<MarketplaceInstall>, sqlx::Error> {
    sqlx::query_as(
        "SELECT split_part(i.note, ':', 2) AS slug, a.id, a.name, a.status,
                split_part(i.note, ':', 3) AS version, a.memory_mb,
                t.id AS tenant_id, t.username AS tenant, n.name AS node
         FROM runtime_apps a
         JOIN runtime_app_images l ON l.app_id = a.id
         JOIN container_images i ON i.id = l.image_id
         JOIN tenants t ON t.id = a.tenant_id
         JOIN nodes n ON n.id = t.node_id
         WHERE starts_with(i.note, 'marketplace:')
         ORDER BY t.username, a.name",
    )
    .fetch_all(pool)
    .await
}

/// The marketplace software the administrator installed (offered to customers).
///
/// # Errors
/// Database errors.
pub async fn offered_marketplace(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT split_part(note, ':', 2) FROM container_images
         WHERE enabled AND starts_with(note, 'marketplace:')",
    )
    .fetch_all(pool)
    .await
}
