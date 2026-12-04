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
    /// How many domains are served on it (for the main address: also every domain of the node
    /// that has no address of its own).
    pub domains: i64,
    /// How many accounts those domains belong to.
    pub accounts: i64,
    /// The node had it on an interface when it last reported.
    pub on_interface: bool,
    /// The panel puts it on its interface (T20.03).
    pub configured: bool,
    /// Why the node could not put it there.
    pub config_error: Option<String>,
}

/// Which addresses to list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Only this node's.
    pub node_id: Option<Uuid>,
    /// Only addresses whose text contains this, or that serve an account whose name contains
    /// it.
    pub q: Option<String>,
}

/// The columns of [`NodeIp`], for `concat!`.
macro_rules! select {
    () => {
        "SELECT i.id, i.node_id, n.name AS node_name, host(i.address) AS address,
        family(i.address) AS family, i.prefix, i.interface, i.kind, i.is_main, i.locked,
        i.enabled, i.note, i.origin,
        extract(epoch FROM i.last_seen_at)::bigint AS last_seen_at,
        extract(epoch FROM i.created_at)::bigint AS created_at,
        (SELECT count(*) FROM domains d JOIN tenants t ON t.id = d.tenant_id
         WHERE CASE WHEN family(i.address) = 4 THEN d.ipv4_id ELSE d.ipv6_id END = i.id
            OR (i.is_main AND t.node_id = i.node_id
                AND CASE WHEN family(i.address) = 4 THEN d.ipv4_id ELSE d.ipv6_id END IS NULL)
        ) AS domains,
        (SELECT count(DISTINCT t.id) FROM domains d JOIN tenants t ON t.id = d.tenant_id
         WHERE CASE WHEN family(i.address) = 4 THEN d.ipv4_id ELSE d.ipv6_id END = i.id
            OR (i.is_main AND t.node_id = i.node_id
                AND CASE WHEN family(i.address) = 4 THEN d.ipv4_id ELSE d.ipv6_id END IS NULL)
        ) AS accounts,
        (i.last_seen_at IS NOT NULL AND i.last_seen_at >= (
             SELECT max(o.last_seen_at) FROM node_ips o WHERE o.node_id = i.node_id
         ) - interval '5 minutes') AS on_interface,
        i.configured, i.config_error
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
           AND ($2::text IS NULL OR host(i.address) LIKE $2
                OR EXISTS (SELECT 1 FROM domains d JOIN tenants t ON t.id = d.tenant_id
                           WHERE t.username LIKE $2
                             AND (CASE WHEN family(i.address) = 4 THEN d.ipv4_id ELSE d.ipv6_id END = i.id
                                  OR (i.is_main AND t.node_id = i.node_id
                                      AND CASE WHEN family(i.address) = 4 THEN d.ipv4_id ELSE d.ipv6_id END IS NULL))))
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

/// Changes to one address; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes<'a> {
    /// The length of its prefix.
    pub prefix: Option<i16>,
    /// `shared` or `dedicated`.
    pub kind: Option<&'a str>,
    /// Never handed out by itself.
    pub locked: Option<bool>,
    /// In use.
    pub enabled: Option<bool>,
    /// The note.
    pub note: Option<&'a str>,
    /// Make it the main address of its family (the old main one stops being it).
    pub make_main: bool,
    /// The panel puts it on its interface.
    pub configured: Option<bool>,
}

/// Why a change or a removal was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// No such address.
    NotFound,
    /// The main address cannot be switched off, made dedicated or removed.
    IsMain(String),
    /// Domains are served on it: it cannot be switched off or removed.
    InUse {
        /// The address.
        address: String,
        /// Some of the domains (at most 20).
        domains: Vec<String>,
    },
    /// More than one account uses it: it cannot be made dedicated.
    SharedByAccounts(String),
    /// The node has it on an interface: it would come back with the next scan.
    OnInterface(String),
    /// A main address must be on, shared and not kept back.
    NotUsable(String),
    /// The prefix does not fit the family.
    BadPrefix,
    /// The panel can only put an address on a known interface.
    NoInterface(String),
}

/// Some of the domains served on an address (by its own choice, or as the node's main one).
async fn domains_on(conn: &mut PgConnection, ip: &NodeIp) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT d.fqdn FROM domains d JOIN tenants t ON t.id = d.tenant_id
         WHERE CASE WHEN $2 = 4 THEN d.ipv4_id ELSE d.ipv6_id END = $1
            OR ($3 AND t.node_id = $4 AND CASE WHEN $2 = 4 THEN d.ipv4_id ELSE d.ipv6_id END IS NULL)
         ORDER BY d.fqdn LIMIT 20",
    )
    .bind(ip.id)
    .bind(ip.family)
    .bind(ip.is_main)
    .bind(ip.node_id)
    .fetch_all(&mut *conn)
    .await
}

async fn get_in(conn: &mut PgConnection, id: Uuid) -> Result<Option<NodeIp>, sqlx::Error> {
    sqlx::query_as(concat!(select!(), " WHERE i.id = $1 FOR UPDATE OF i"))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
}

/// Changes one address. Returns it as it is now, or why the change was refused (nothing is
/// changed then).
///
/// # Errors
/// Database errors.
pub async fn update(
    conn: &mut PgConnection,
    id: Uuid,
    changes: &Changes<'_>,
) -> Result<Result<NodeIp, Refusal>, sqlx::Error> {
    let Some(ip) = get_in(conn, id).await? else {
        return Ok(Err(Refusal::NotFound));
    };
    let max = if ip.family == 4 { 32 } else { 128 };
    if changes.prefix.is_some_and(|p| !(1..=max).contains(&p)) {
        return Ok(Err(Refusal::BadPrefix));
    }
    let enabled = changes.enabled.unwrap_or(ip.enabled);
    let kind = changes.kind.unwrap_or(&ip.kind);
    let locked = changes.locked.unwrap_or(ip.locked);
    let main = ip.is_main || changes.make_main;
    if main && (!enabled || kind != "shared") {
        return Ok(Err(if ip.is_main {
            Refusal::IsMain(ip.address)
        } else {
            Refusal::NotUsable(ip.address)
        }));
    }
    if changes.make_main && !ip.is_main && locked {
        return Ok(Err(Refusal::NotUsable(ip.address)));
    }
    if changes.configured == Some(true) && ip.interface.is_none() {
        return Ok(Err(Refusal::NoInterface(ip.address)));
    }
    if !enabled && ip.enabled && ip.domains > 0 {
        let domains = domains_on(conn, &ip).await?;
        return Ok(Err(Refusal::InUse {
            address: ip.address,
            domains,
        }));
    }
    if kind == "dedicated" && ip.kind != "dedicated" && ip.accounts > 1 {
        return Ok(Err(Refusal::SharedByAccounts(ip.address)));
    }
    if changes.make_main && !ip.is_main {
        sqlx::query(
            "UPDATE node_ips SET is_main = false
             WHERE node_id = $1 AND family(address) = $2 AND is_main",
        )
        .bind(ip.node_id)
        .bind(ip.family)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "UPDATE node_ips SET prefix = coalesce($2, prefix), kind = $3, locked = $4, enabled = $5,
             note = coalesce($6, note), is_main = $7, configured = coalesce($8, configured),
             config_error = CASE WHEN $8 IS NULL THEN config_error ELSE NULL END
         WHERE id = $1",
    )
    .bind(id)
    .bind(changes.prefix)
    .bind(kind)
    .bind(locked)
    .bind(enabled)
    .bind(changes.note)
    .bind(main)
    .bind(changes.configured)
    .execute(&mut *conn)
    .await?;
    Ok(get_in(conn, id).await?.ok_or(Refusal::NotFound))
}

/// Removes these addresses, all or none. Returns the ones removed, or why one of them could
/// not be (nothing is removed then).
///
/// # Errors
/// Database errors.
pub async fn delete_many(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Result<Vec<NodeIp>, Refusal>, sqlx::Error> {
    let mut gone = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(ip) = get_in(conn, *id).await? else {
            return Ok(Err(Refusal::NotFound));
        };
        if ip.is_main {
            return Ok(Err(Refusal::IsMain(ip.address)));
        }
        if ip.domains > 0 {
            let domains = domains_on(conn, &ip).await?;
            return Ok(Err(Refusal::InUse {
                address: ip.address,
                domains,
            }));
        }
        // One the panel put there itself is taken off the interface with it.
        if ip.on_interface && !ip.configured {
            return Ok(Err(Refusal::OnInterface(ip.address)));
        }
        gone.push(ip);
    }
    sqlx::query("DELETE FROM node_ips WHERE id = ANY($1)")
        .bind(ids)
        .execute(&mut *conn)
        .await?;
    Ok(Ok(gone))
}

/// An address an administrator adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAddress<'a> {
    /// The address.
    pub address: IpAddr,
    /// The length of its prefix.
    pub prefix: i16,
    /// The interface it is (or will be) on.
    pub interface: Option<&'a str>,
    /// `shared` or `dedicated`.
    pub kind: &'a str,
    /// In use.
    pub enabled: bool,
    /// The note.
    pub note: &'a str,
    /// The panel puts it on the interface.
    pub configured: bool,
}

/// Adds addresses to a node's list. Returns the ids of the ones added and the addresses that
/// were already there (left as they are).
///
/// # Errors
/// Database errors.
pub async fn add_manual(
    conn: &mut PgConnection,
    node_id: Uuid,
    items: &[NewAddress<'_>],
) -> Result<(Vec<Uuid>, Vec<String>), sqlx::Error> {
    let mut added = Vec::new();
    let mut skipped = Vec::new();
    for item in items {
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO node_ips (node_id, address, prefix, interface, kind, enabled, note, origin, configured)
             VALUES ($1, $2::text::inet, $3, $4, $5, $6, $7, 'manual', $8)
             ON CONFLICT (node_id, address) DO NOTHING
             RETURNING id",
        )
        .bind(node_id)
        .bind(item.address.to_string())
        .bind(item.prefix)
        .bind(item.interface)
        .bind(item.kind)
        .bind(item.enabled)
        .bind(item.note)
        .bind(item.configured)
        .fetch_optional(&mut *conn)
        .await?;
        match id {
            Some(id) => added.push(id),
            None => skipped.push(item.address.to_string()),
        }
    }
    Ok((added, skipped))
}

/// The interfaces a node reported addresses on.
///
/// # Errors
/// Database errors.
pub async fn interfaces(pool: &PgPool, node_id: Uuid) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT interface FROM node_ips
         WHERE node_id = $1 AND interface IS NOT NULL AND origin = 'detected'
         ORDER BY interface",
    )
    .bind(node_id)
    .fetch_all(pool)
    .await
}

/// The interface of the node's main address of a family.
///
/// # Errors
/// Database errors.
pub async fn main_interface(
    pool: &PgPool,
    node_id: Uuid,
    family: i32,
) -> Result<Option<String>, sqlx::Error> {
    Ok(sqlx::query_scalar(
        "SELECT interface FROM node_ips
         WHERE node_id = $1 AND family(address) = $2 AND is_main",
    )
    .bind(node_id)
    .bind(family)
    .fetch_optional(pool)
    .await?
    .flatten())
}

/// An address the panel puts on an interface.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Configured {
    /// The interface.
    pub interface: String,
    /// The address.
    pub address: String,
    /// The length of its prefix.
    pub prefix: i16,
}

/// The addresses the panel puts on a node's interfaces, in a fixed order.
///
/// # Errors
/// Database errors.
pub async fn configured_of(pool: &PgPool, node_id: Uuid) -> Result<Vec<Configured>, sqlx::Error> {
    sqlx::query_as(
        "SELECT interface, host(address) AS address, prefix FROM node_ips
         WHERE node_id = $1 AND configured AND interface IS NOT NULL
         ORDER BY interface, family(address), address",
    )
    .bind(node_id)
    .fetch_all(pool)
    .await
}

/// Records how putting the panel's addresses on a node went: the ones in `failed` could not be
/// put there; `error`: none of them could (the node could not do it at all).
///
/// # Errors
/// Database errors.
pub async fn record_configuration(
    pool: &PgPool,
    node_id: Uuid,
    failed: &[String],
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    let error = error.map(|e| e.chars().take(300).collect::<String>());
    sqlx::query(
        "UPDATE node_ips SET config_error = CASE
             WHEN $3::text IS NOT NULL THEN $3
             WHEN host(address) = ANY($2) THEN 'it could not be put on its interface'
             ELSE NULL END
         WHERE node_id = $1 AND configured",
    )
    .bind(node_id)
    .bind(failed)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}
