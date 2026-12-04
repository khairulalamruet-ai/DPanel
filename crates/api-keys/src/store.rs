//! The keys in PostgreSQL. A key is `bpk_` and 43 characters of base64url (32 random bytes);
//! only its SHA-256 is stored, with its first characters to recognise it by.

use std::net::IpAddr;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlx::{PgPool, Row as _, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

/// What every key starts with.
pub const PREFIX: &str = "bpk_";
/// The most keys one account may have.
pub const MAX_KEYS: i64 = 50;

/// A key as listed (never its secret).
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ApiKey {
    /// Id.
    pub id: Uuid,
    /// `api` or `mcp`.
    pub kind: String,
    /// Notes: what the key is for.
    pub name: String,
    /// Its first characters (`bpk_Ab12`).
    pub prefix: String,
    /// Every tool.
    pub all_tools: bool,
    /// The tools when not every one.
    pub tools: Vec<String>,
    /// Where it may be used from; empty is anywhere.
    pub allowed_ips: Vec<String>,
    /// RFC 3339.
    pub created_at: String,
    /// RFC 3339, when it was last used.
    pub last_used_at: Option<String>,
    /// RFC 3339, when it stops working.
    pub expires_at: Option<String>,
}

/// What the gate needs to know about the key a request brings.
#[derive(Debug, Clone)]
pub struct Found {
    /// The key.
    pub key: ApiKey,
    /// Its owner.
    pub account_id: Uuid,
    /// Whether it has expired.
    pub expired: bool,
    /// Unix seconds it was made.
    pub created_unix: i64,
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn key_of(row: &PgRow) -> Result<ApiKey, sqlx::Error> {
    Ok(ApiKey {
        id: row.try_get("id")?,
        kind: row.try_get("kind")?,
        name: row.try_get("name")?,
        prefix: row.try_get("prefix")?,
        all_tools: row.try_get("all_tools")?,
        tools: row.try_get("tools")?,
        allowed_ips: row.try_get("allowed_ips")?,
        created_at: rfc3339(row.try_get("created_at")?),
        last_used_at: row
            .try_get::<Option<OffsetDateTime>, _>("last_used_at")?
            .map(rfc3339),
        expires_at: row
            .try_get::<Option<OffsetDateTime>, _>("expires_at")?
            .map(rfc3339),
    })
}

/// The columns every query returns (a macro, so the queries stay fixed text).
macro_rules! columns {
    () => {
        "id, account_id, kind, name, prefix, all_tools, tools, allowed_ips, created_at, last_used_at, expires_at"
    };
}

/// The SHA-256 of a key's text.
#[must_use]
pub fn digest(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

/// A new key's text.
///
/// # Errors
/// When the OS has no randomness to give.
pub fn generate() -> Result<String, getrandom::Error> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw)?;
    Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(raw)))
}

/// Whether a text has the form of a key (before it is looked up).
#[must_use]
pub fn looks_like_key(s: &str) -> bool {
    s.strip_prefix(PREFIX).is_some_and(|rest| {
        rest.len() == 43
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// An address or a network (`203.0.113.0/24`, `2001:db8::/32`).
#[must_use]
pub fn valid_ip_rule(rule: &str) -> bool {
    let (addr, bits) = rule
        .split_once('/')
        .map_or((rule, None), |(a, b)| (a, Some(b)));
    let Ok(ip) = addr.parse::<IpAddr>() else {
        return false;
    };
    let max = if ip.is_ipv4() { 32 } else { 128 };
    bits.is_none_or(|b| b.parse::<u32>().is_ok_and(|b| b <= max))
}

/// Whether `ip` is allowed by the rules (no rules: anywhere).
#[must_use]
pub fn ip_allowed(rules: &[String], ip: Option<IpAddr>) -> bool {
    if rules.is_empty() {
        return true;
    }
    let Some(ip) = ip else {
        return false;
    };
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    };
    rules.iter().any(|rule| {
        let (addr, bits) = rule
            .split_once('/')
            .map_or((rule.as_str(), None), |(a, b)| (a, Some(b)));
        let Ok(net) = addr.parse::<IpAddr>() else {
            return false;
        };
        match (net, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) => {
                let bits = bits
                    .and_then(|b| b.parse::<u32>().ok())
                    .unwrap_or(32)
                    .min(32);
                let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
                u32::from(n) & mask == u32::from(i) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(i)) => {
                let bits = bits
                    .and_then(|b| b.parse::<u32>().ok())
                    .unwrap_or(128)
                    .min(128);
                let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
                u128::from(n) & mask == u128::from(i) & mask
            }
            _ => false,
        }
    })
}

/// An account's keys of one kind (or every kind), newest first.
///
/// # Errors
/// Database errors.
pub async fn list(
    pool: &PgPool,
    account: Uuid,
    kind: Option<&str>,
) -> Result<Vec<ApiKey>, sqlx::Error> {
    sqlx::query(concat!(
        "SELECT ",
        columns!(),
        " FROM api_keys WHERE account_id = $1 AND ($2::text IS NULL OR kind = $2) ORDER BY created_at DESC"
    ))
    .bind(account)
    .bind(kind)
    .fetch_all(pool)
    .await?
    .iter()
    .map(key_of)
    .collect()
}

/// What a new or changed key may do.
#[derive(Debug, Clone)]
pub struct Grant {
    /// Notes.
    pub name: String,
    /// Every tool.
    pub all_tools: bool,
    /// The tools.
    pub tools: Vec<String>,
    /// Where it may be used from.
    pub allowed_ips: Vec<String>,
}

/// Stores a new key (its text is `secret`) unless the account has [`MAX_KEYS`] already.
///
/// # Errors
/// Database errors; `Ok(None)` when the account has too many keys.
pub async fn create(
    pool: &PgPool,
    account: Uuid,
    kind: &str,
    secret: &str,
    grant: &Grant,
    expires_in_days: Option<u32>,
) -> Result<Option<ApiKey>, sqlx::Error> {
    let prefix: String = secret.chars().take(8).collect();
    sqlx::query(concat!(
        "INSERT INTO api_keys (account_id, kind, name, prefix, secret_sha256, all_tools, tools, allowed_ips, expires_at)
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, now() + make_interval(days => $9)
         WHERE (SELECT count(*) FROM api_keys WHERE account_id = $1) < $10
         RETURNING ",
        columns!(),
        ""
    ))
    .bind(account)
    .bind(kind)
    .bind(&grant.name)
    .bind(prefix)
    .bind(digest(secret).as_slice())
    .bind(grant.all_tools)
    .bind(&grant.tools)
    .bind(&grant.allowed_ips)
    .bind(expires_in_days.and_then(|d| i32::try_from(d).ok()))
    .bind(MAX_KEYS)
    .fetch_optional(pool)
    .await?
    .as_ref()
    .map(key_of)
    .transpose()
}

/// Changes what an account's key may do.
///
/// # Errors
/// Database errors; `Ok(None)` when the account has no such key.
pub async fn update(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    grant: &Grant,
) -> Result<Option<ApiKey>, sqlx::Error> {
    sqlx::query(concat!(
        "UPDATE api_keys SET name = $3, all_tools = $4, tools = $5, allowed_ips = $6
         WHERE account_id = $1 AND id = $2 RETURNING ",
        columns!(),
        ""
    ))
    .bind(account)
    .bind(id)
    .bind(&grant.name)
    .bind(grant.all_tools)
    .bind(&grant.tools)
    .bind(&grant.allowed_ips)
    .fetch_optional(pool)
    .await?
    .as_ref()
    .map(key_of)
    .transpose()
}

/// Removes an account's keys; returns how many went.
///
/// # Errors
/// Database errors.
pub async fn delete(pool: &PgPool, account: Uuid, ids: &[Uuid]) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("DELETE FROM api_keys WHERE account_id = $1 AND id = ANY($2)")
            .bind(account)
            .bind(ids)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// The key a request brings, by its text.
///
/// # Errors
/// Database errors.
pub async fn find(pool: &PgPool, secret: &str) -> Result<Option<Found>, sqlx::Error> {
    let Some(row) = sqlx::query(concat!(
        "SELECT ",
        columns!(),
        ", (expires_at IS NOT NULL AND expires_at <= now()) AS expired,
                extract(epoch FROM created_at)::bigint AS created_unix
         FROM api_keys WHERE secret_sha256 = $1"
    ))
    .bind(digest(secret).as_slice())
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(Found {
        key: key_of(&row)?,
        account_id: row.try_get("account_id")?,
        expired: row.try_get("expired")?,
        created_unix: row.try_get("created_unix")?,
    }))
}

/// Notes that a key was used (at most once a minute per key).
///
/// # Errors
/// Database errors.
pub async fn touch(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE api_keys SET last_used_at = now()
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the MCP endpoint answers.
///
/// # Errors
/// Database errors.
pub async fn mcp_enabled(pool: &PgPool) -> Result<bool, sqlx::Error> {
    Ok(
        sqlx::query_scalar("SELECT mcp_enabled FROM api_key_settings")
            .fetch_optional(pool)
            .await?
            .unwrap_or(true),
    )
}

/// Switches the MCP endpoint on or off.
///
/// # Errors
/// Database errors.
pub async fn set_mcp_enabled(pool: &PgPool, on: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO api_key_settings (id, mcp_enabled) VALUES (true, $1)
         ON CONFLICT (id) DO UPDATE SET mcp_enabled = excluded.mcp_enabled",
    )
    .bind(on)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_one_form() {
        let k = generate().unwrap();
        assert!(looks_like_key(&k), "{k}");
        assert!(!looks_like_key("bpk_short"));
        assert!(!looks_like_key(&k.replace("bpk_", "xyz_")));
        assert_ne!(digest(&k), digest(&generate().unwrap()));
    }

    #[test]
    fn address_rules_are_checked() {
        let rules = vec!["203.0.113.0/24".to_owned(), "2001:db8::1".to_owned()];
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        assert!(ip_allowed(&rules, ip("203.0.113.77")));
        assert!(ip_allowed(&rules, ip("::ffff:203.0.113.5")));
        assert!(!ip_allowed(&rules, ip("198.51.100.1")));
        assert!(ip_allowed(&rules, ip("2001:db8::1")));
        assert!(!ip_allowed(&rules, ip("2001:db8::2")));
        assert!(!ip_allowed(&rules, None));
        assert!(ip_allowed(&[], None));
        assert!(ip_allowed(&["0.0.0.0/0".to_owned()], ip("8.8.8.8")));
        for good in ["1.2.3.4", "10.0.0.0/8", "::1", "2001:db8::/32"] {
            assert!(valid_ip_rule(good), "{good}");
        }
        for bad in ["", "1.2.3", "10.0.0.0/33", "x/8", "::/129"] {
            assert!(!valid_ip_rule(bad), "{bad}");
        }
    }
}
