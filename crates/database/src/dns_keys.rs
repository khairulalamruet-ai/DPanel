//! The DNSSEC keys of zones (T21.08).

use sqlx::{PgConnection, PgPool, types::Uuid};

/// A key, without its private part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// Id.
    pub id: Uuid,
    /// The zone.
    pub zone_id: Uuid,
    /// `ksk`, `zsk` or `csk`.
    pub key_type: String,
    /// `ECDSAP256SHA256`, ...
    pub algorithm: String,
    /// Whether it signs.
    pub active: bool,
    /// Its key tag.
    pub key_tag: i32,
    /// The DNSKEY record's data.
    pub dnskey: String,
    /// Its DS records.
    pub ds: Vec<String>,
    /// When it was made (Unix seconds).
    pub created_at: i64,
}

/// What to keep of a new key.
#[derive(Debug, Clone)]
pub struct NewKey<'a> {
    /// The zone.
    pub zone_id: Uuid,
    /// `ksk`, `zsk` or `csk`.
    pub key_type: &'a str,
    /// The algorithm's name.
    pub algorithm: &'a str,
    /// Whether it signs.
    pub active: bool,
    /// Its key tag.
    pub key_tag: u16,
    /// The DNSKEY record's data.
    pub dnskey: &'a str,
    /// Its DS records.
    pub ds: &'a [String],
    /// The private key, sealed with [`key_context`].
    pub private_key_enc: &'a [u8],
}

/// What a zone's private key is sealed to: that zone and that key.
#[must_use]
pub fn key_context(zone_id: Uuid, dnskey: &str) -> Vec<u8> {
    format!("dns_key:{zone_id}:{dnskey}").into_bytes()
}

/// The keys of a zone, oldest first.
///
/// # Errors
/// Database errors.
pub async fn of_zone(pool: &PgPool, zone_id: Uuid) -> Result<Vec<Key>, sqlx::Error> {
    sqlx::query_as!(
        Key,
        r#"SELECT id, zone_id, key_type, algorithm, active, key_tag, dnskey, ds,
                  extract(epoch FROM created_at)::bigint AS "created_at!"
           FROM dns_keys WHERE zone_id = $1 ORDER BY created_at, id"#,
        zone_id,
    )
    .fetch_all(pool)
    .await
}

/// Keeps a new key.
///
/// # Errors
/// Database errors.
pub async fn insert(conn: &mut PgConnection, key: &NewKey<'_>) -> Result<Key, sqlx::Error> {
    sqlx::query_as!(
        Key,
        r#"INSERT INTO dns_keys (zone_id, key_type, algorithm, active, key_tag, dnskey, ds,
                                 private_key_enc)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
           ON CONFLICT (zone_id, dnskey) DO UPDATE SET active = EXCLUDED.active
           RETURNING id, zone_id, key_type, algorithm, active, key_tag, dnskey, ds,
                     extract(epoch FROM created_at)::bigint AS "created_at!""#,
        key.zone_id,
        key.key_type,
        key.algorithm,
        key.active,
        i32::from(key.key_tag),
        key.dnskey,
        key.ds,
        key.private_key_enc,
    )
    .fetch_one(conn)
    .await
}

/// Turns a key on or off; whether it was there.
///
/// # Errors
/// Database errors.
pub async fn set_active(
    conn: &mut PgConnection,
    id: Uuid,
    active: bool,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query!("UPDATE dns_keys SET active = $2 WHERE id = $1", id, active)
        .execute(conn)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Forgets keys; returns how many there were.
///
/// # Errors
/// Database errors.
pub async fn delete(conn: &mut PgConnection, ids: &[Uuid]) -> Result<u64, sqlx::Error> {
    let done = sqlx::query!("DELETE FROM dns_keys WHERE id = ANY($1)", ids)
        .execute(conn)
        .await?;
    Ok(done.rows_affected())
}

/// A key's sealed private key (opened with [`key_context`]), to put the same key on another
/// server (T21.06).
///
/// # Errors
/// Database errors.
pub async fn sealed_private(pool: &PgPool, id: Uuid) -> Result<Option<Vec<u8>>, sqlx::Error> {
    sqlx::query_scalar::<_, Vec<u8>>("SELECT private_key_enc FROM dns_keys WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}
