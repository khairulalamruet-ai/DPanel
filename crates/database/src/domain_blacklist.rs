//! Names no hosting account may add (T21.05).

use sqlx::{PgConnection, PgPool, types::Uuid};

/// One rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Id.
    pub id: Uuid,
    /// The name, lower-case ASCII.
    pub name: String,
    /// `exact` (this name) or `suffix` (this name and every name below it).
    pub r#match: String,
    /// Why, for administrators.
    pub reason: String,
    /// Who added it.
    pub created_by: Option<Uuid>,
    /// When (Unix seconds).
    pub created_at: i64,
}

/// Every rule, by name.
///
/// # Errors
/// Database errors.
pub async fn list(pool: &PgPool) -> Result<Vec<Rule>, sqlx::Error> {
    sqlx::query_as!(
        Rule,
        r#"SELECT id, name, match AS "match", reason, created_by,
                  extract(epoch FROM created_at)::bigint AS "created_at!"
           FROM domain_blacklist ORDER BY name, match"#,
    )
    .fetch_all(pool)
    .await
}

/// Whether a name is closed by a rule: one for the name itself, or a `suffix` rule for a name
/// it lies below.
///
/// # Errors
/// Database errors.
pub async fn blocks(pool: &PgPool, fqdn: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM domain_blacklist
               WHERE name = $1 OR (match = 'suffix' AND $1 LIKE '%.' || name)
           ) AS "blocked!""#,
        fqdn,
    )
    .fetch_one(pool)
    .await
}

/// Adds rules (name, `exact` or `suffix`); one that exists already is left as it is. Returns
/// the rules added.
///
/// # Errors
/// Database errors.
pub async fn add(
    conn: &mut PgConnection,
    rules: &[(String, &'static str)],
    reason: &str,
    created_by: Uuid,
) -> Result<Vec<Rule>, sqlx::Error> {
    let mut added = Vec::new();
    for (name, kind) in rules {
        if let Some(rule) = sqlx::query_as!(
            Rule,
            r#"INSERT INTO domain_blacklist (name, match, reason, created_by)
               VALUES ($1, $2, $3, $4)
               ON CONFLICT (name, match) DO NOTHING
               RETURNING id, name, match AS "match", reason, created_by,
                         extract(epoch FROM created_at)::bigint AS "created_at!""#,
            name,
            *kind,
            reason,
            created_by,
        )
        .fetch_optional(&mut *conn)
        .await?
        {
            added.push(rule);
        }
    }
    Ok(added)
}

/// Deletes rules; returns the names of those that were there.
///
/// # Errors
/// Database errors.
pub async fn delete(conn: &mut PgConnection, ids: &[Uuid]) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar!(
        "DELETE FROM domain_blacklist WHERE id = ANY($1) RETURNING name",
        ids,
    )
    .fetch_all(conn)
    .await
}

/// Domains on the panel a rule closes (they are not touched), by name, at most `limit`.
///
/// # Errors
/// Database errors.
pub async fn hosted_matches(
    pool: &PgPool,
    name: &str,
    kind: &str,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar!(
        "SELECT fqdn FROM domains
         WHERE fqdn = $1 OR ($2 = 'suffix' AND fqdn LIKE '%.' || $1)
         ORDER BY fqdn LIMIT $3",
        name,
        kind,
        limit,
    )
    .fetch_all(pool)
    .await
}

/// Whether a name is one of the panel's own: a node's hostname.
///
/// # Errors
/// Database errors.
pub async fn is_node_hostname(pool: &PgPool, fqdn: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM nodes WHERE lower(hostname) = $1) AS "found!""#,
        fqdn,
    )
    .fetch_one(pool)
    .await
}
