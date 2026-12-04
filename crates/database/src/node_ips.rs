//! The `node_ips` table (T20.01): every address a node has, found on its interfaces or entered by
//! an administrator, and which one is the node's main address of each family.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use sqlx::{PgConnection, PgPool, types::Uuid};

/// One address of one node.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct NodeIp {
    /// The row.
    pub id: Uuid,
    /// The node.
    pub node_id: Uuid,
    /// The node's name.
    pub node_name: String,
    /// The address, as text.
    pub address: String,
    /// 4 or 6.
    pub family: i32,
    /// The length of its network prefix.
    pub prefix: i16,
    /// The interface it was found on.
    pub interface: Option<String>,
    /// `shared` or `dedicated`.
    pub kind: String,
    /// The node's main address of its family.
    pub is_main: bool,
    /// Never handed out by itself.
    pub locked: bool,
    /// In use; a switched-off address is given to nothing.
    pub enabled: bool,
    /// The administrator's note.
    pub note: String,
    /// `detected` or `manual`.
    pub origin: String,
    /// When the node last reported it (Unix seconds); none for one it never reported.
    pub last_seen_at: Option<i64>,
    /// When the row was made (Unix seconds).
    pub created_at: i64,
}

/// Which addresses to list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Only this node's.
    pub node_id: Option<Uuid>,
    /// Only addresses whose text contains this.
    pub q: Option<String>,
}

/// The columns of [`NodeIp`], for `concat!`.
macro_rules! select {
    () => {
        "SELECT i.id, i.node_id, n.name AS node_name, host(i.address) AS address,
        family(i.address) AS family, i.prefix, i.interface, i.kind, i.is_main, i.locked,
        i.enabled, i.note, i.origin,
        extract(epoch FROM i.last_seen_at)::bigint AS last_seen_at,
        extract(epoch FROM i.created_at)::bigint AS created_at
     FROM node_ips i JOIN nodes n ON n.id = i.node_id"
    };
}

/// The addresses, by node, IPv4 first, in address order.
///
/// # Errors
/// Database errors.
pub async fn list(pool: &PgPool, filter: &Filter) -> Result<Vec<NodeIp>, sqlx::Error> {
    let q = filter
        .q
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(|q| {
            format!(
                "%{}%",
                q.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        });
    sqlx::query_as(concat!(
        select!(),
        "
         WHERE n.status <> 'revoked'
           AND ($1::uuid IS NULL OR i.node_id = $1)
           AND ($2::text IS NULL OR host(i.address) LIKE $2)
         ORDER BY n.name, family(i.address), i.address
         LIMIT 5000"
    ))
    .bind(filter.node_id)
    .bind(q)
    .fetch_all(pool)
    .await
}

/// One address.
///
/// # Errors
/// Database errors.
pub async fn get(pool: &PgPool, id: Uuid) -> Result<Option<NodeIp>, sqlx::Error> {
    sqlx::query_as(concat!(select!(), " WHERE i.id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// An address a node reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected<'a> {
    /// The interface.
    pub interface: &'a str,
    /// The address.
    pub address: IpAddr,
    /// The length of its prefix.
    pub prefix: u8,
}

/// Keeps what a node reported: new addresses are added, known ones get their interface and
/// the time they were seen (an address the node no longer has is kept). A family without a
/// main address gets one: a public one before a private one. Returns how many were new.
///
/// # Errors
/// Database errors.
pub async fn record_detected(
    conn: &mut PgConnection,
    node_id: Uuid,
    items: &[Detected<'_>],
) -> Result<u64, sqlx::Error> {
    let mut added = 0;
    for item in items {
        let max = if item.address.is_ipv4() { 32 } else { 128 };
        if item.prefix == 0
            || item.prefix > max
            || item.interface.is_empty()
            || item.interface.len() > 15
        {
            continue;
        }
        let inserted: bool = sqlx::query_scalar(
            "INSERT INTO node_ips (node_id, address, prefix, interface, origin, last_seen_at)
             VALUES ($1, $2::text::inet, $3, $4, 'detected', now())
             ON CONFLICT (node_id, address) DO UPDATE SET
                 interface = EXCLUDED.interface,
                 prefix = CASE WHEN node_ips.origin = 'detected'
                                 OR node_ips.prefix = CASE WHEN family(node_ips.address) = 4 THEN 32 ELSE 128 END
                               THEN EXCLUDED.prefix ELSE node_ips.prefix END,
                 last_seen_at = now()
             RETURNING (xmax = 0)",
        )
        .bind(node_id)
        .bind(item.address.to_string())
        .bind(i16::from(item.prefix))
        .bind(item.interface)
        .fetch_one(&mut *conn)
        .await?;
        if inserted {
            added += 1;
        }
    }
    for family in [4_i32, 6] {
        sqlx::query(
            "UPDATE node_ips SET is_main = true
             WHERE id = (
                 SELECT id FROM node_ips
                 WHERE node_id = $1 AND family(address) = $2 AND enabled AND kind = 'shared'
                   AND last_seen_at IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM node_ips m
                                   WHERE m.node_id = $1 AND family(m.address) = $2 AND m.is_main)
                 ORDER BY (address << '10.0.0.0/8' OR address << '172.16.0.0/12'
                           OR address << '192.168.0.0/16' OR address << '100.64.0.0/10'
                           OR address << 'fc00::/7'),
                          locked, created_at, address
                 LIMIT 1)",
        )
        .bind(node_id)
        .bind(family)
        .execute(&mut *conn)
        .await?;
    }
    Ok(added)
}

/// The node's main IPv4 and IPv6 addresses (what domains get when nothing else is chosen),
/// falling back to the address it connected from.
///
/// # Errors
/// Database errors.
pub async fn main_addresses(
    conn: &mut PgConnection,
    node_id: Uuid,
) -> Result<(Option<Ipv4Addr>, Option<Ipv6Addr>), sqlx::Error> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT host(address) FROM node_ips WHERE node_id = $1 AND is_main ORDER BY family(address)",
    )
    .bind(node_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut v4 = rows.iter().find_map(|r| r.parse::<Ipv4Addr>().ok());
    let mut v6 = rows.iter().find_map(|r| r.parse::<Ipv6Addr>().ok());
    if v4.is_none() && v6.is_none() {
        let fallback: Option<String> = sqlx::query_scalar(
            "SELECT host(public_ip) FROM nodes WHERE id = $1 AND public_ip IS NOT NULL",
        )
        .bind(node_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(text) = fallback {
            v4 = text.parse().ok();
            v6 = text.parse().ok();
        }
    }
    Ok((v4, v6))
}
