//! Which address each domain is served on (T20.04). A domain names an address of its node per
//! family (`domains.ipv4_id`, `ipv6_id`) or none: the node's main address. Addresses are chosen
//! for a domain that has a zone of its own (main, addon, alias); its subdomains follow it, and
//! the A and AAAA records of its zone that pointed at the old address point at the new one.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use sqlx::{PgConnection, PgPool, types::Uuid};

/// A domain and the addresses it is served on.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct DomainIps {
    /// The domain.
    pub domain_id: Uuid,
    /// Its name.
    pub fqdn: String,
    /// `primary`, `addon`, `sub` or `alias`.
    pub kind: String,
    /// The account.
    pub tenant_id: Uuid,
    /// The account's name.
    pub username: String,
    /// The node.
    pub node_id: Uuid,
    /// The node's name.
    pub node_name: String,
    /// The IPv4 address chosen for it (none: the node's main one).
    pub ipv4_id: Option<Uuid>,
    /// The IPv4 address it is served on.
    pub ipv4: Option<String>,
    /// The IPv6 address chosen for it.
    pub ipv6_id: Option<Uuid>,
    /// The IPv6 address it is served on.
    pub ipv6: Option<String>,
}

/// Which domains to list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Only this node's.
    pub node_id: Option<Uuid>,
    /// Only domains or accounts whose name contains this.
    pub q: Option<String>,
    /// Only domains served on this address.
    pub ip_id: Option<Uuid>,
    /// At most this many.
    pub limit: i64,
    /// After skipping this many.
    pub offset: i64,
}

/// The domains with their addresses, by name; and how many match in all.
///
/// # Errors
/// Database errors.
pub async fn list(pool: &PgPool, f: &Filter) -> Result<(Vec<DomainIps>, i64), sqlx::Error> {
    let q =
        f.q.as_deref()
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
    let rows = sqlx::query_as(
        "SELECT d.id AS domain_id, d.fqdn, d.kind, t.id AS tenant_id, t.username,
                n.id AS node_id, n.name AS node_name,
                d.ipv4_id, coalesce(host(v4.address), host(m4.address)) AS ipv4,
                d.ipv6_id, coalesce(host(v6.address), host(m6.address)) AS ipv6
         FROM domains d
         JOIN tenants t ON t.id = d.tenant_id
         JOIN nodes n ON n.id = t.node_id
         LEFT JOIN node_ips v4 ON v4.id = d.ipv4_id
         LEFT JOIN node_ips v6 ON v6.id = d.ipv6_id
         LEFT JOIN node_ips m4 ON m4.node_id = t.node_id AND m4.is_main AND family(m4.address) = 4
         LEFT JOIN node_ips m6 ON m6.node_id = t.node_id AND m6.is_main AND family(m6.address) = 6
         WHERE t.status <> 'deleting'
           AND ($1::uuid IS NULL OR t.node_id = $1)
           AND ($2::text IS NULL OR d.fqdn LIKE $2 OR t.username LIKE $2)
           AND ($3::uuid IS NULL OR d.ipv4_id = $3 OR d.ipv6_id = $3
                OR (d.ipv4_id IS NULL AND m4.id = $3) OR (d.ipv6_id IS NULL AND m6.id = $3))
         ORDER BY d.fqdn
         LIMIT $4 OFFSET $5",
    )
    .bind(f.node_id)
    .bind(&q)
    .bind(f.ip_id)
    .bind(f.limit)
    .bind(f.offset)
    .fetch_all(pool)
    .await?;
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM domains d
         JOIN tenants t ON t.id = d.tenant_id
         LEFT JOIN node_ips m4 ON m4.node_id = t.node_id AND m4.is_main AND family(m4.address) = 4
         LEFT JOIN node_ips m6 ON m6.node_id = t.node_id AND m6.is_main AND family(m6.address) = 6
         WHERE t.status <> 'deleting'
           AND ($1::uuid IS NULL OR t.node_id = $1)
           AND ($2::text IS NULL OR d.fqdn LIKE $2 OR t.username LIKE $2)
           AND ($3::uuid IS NULL OR d.ipv4_id = $3 OR d.ipv6_id = $3
                OR (d.ipv4_id IS NULL AND m4.id = $3) OR (d.ipv6_id IS NULL AND m6.id = $3))",
    )
    .bind(f.node_id)
    .bind(&q)
    .bind(f.ip_id)
    .fetch_one(pool)
    .await?;
    Ok((rows, total))
}

/// The addresses a domain is served on: its own, else its node's main ones (else the address
/// the node connected from).
///
/// # Errors
/// Database errors.
pub async fn addresses_of(
    conn: &mut PgConnection,
    domain_id: Uuid,
) -> Result<(Option<Ipv4Addr>, Option<Ipv6Addr>), sqlx::Error> {
    let row: Option<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT t.node_id, host(v4.address), host(v6.address)
         FROM domains d JOIN tenants t ON t.id = d.tenant_id
         LEFT JOIN node_ips v4 ON v4.id = d.ipv4_id
         LEFT JOIN node_ips v6 ON v6.id = d.ipv6_id
         WHERE d.id = $1",
    )
    .bind(domain_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((node_id, own4, own6)) = row else {
        return Ok((None, None));
    };
    let (main4, main6) = crate::node_ips::main_addresses(conn, node_id).await?;
    Ok((
        own4.and_then(|a| a.parse().ok()).or(main4),
        own6.and_then(|a| a.parse().ok()).or(main6),
    ))
}

/// A new domain takes the addresses of the domain it belongs to: a subdomain or alias its
/// parent's, a main or addon domain those of the account's main domain.
///
/// # Errors
/// Database errors.
pub async fn inherit(conn: &mut PgConnection, domain_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE domains d SET ipv4_id = src.ipv4_id, ipv6_id = src.ipv6_id
         FROM domains src
         WHERE d.id = $1 AND src.id <> d.id
           AND src.id = coalesce(
               d.parent_domain_id,
               (SELECT p.id FROM domains p
                WHERE p.tenant_id = d.tenant_id AND p.kind = 'primary' AND p.id <> d.id
                LIMIT 1))",
    )
    .bind(domain_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// What to do with one family of a domain's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Leave it.
    Keep,
    /// The node's main address.
    Main,
    /// This address.
    Ip(Uuid),
}

/// Why an assignment was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignRefusal {
    /// No such domain.
    NoDomain(Uuid),
    /// A subdomain follows its parent.
    Subdomain(String),
    /// No such address on the domain's node, or of the other family.
    WrongIp(String),
    /// The address is switched off.
    Disabled(String),
    /// A dedicated address would serve more than one account.
    Dedicated(String),
}

/// One domain whose address changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    /// The domain.
    pub domain_id: Uuid,
    /// Its name.
    pub fqdn: String,
    /// The IPv4 address before and after.
    pub ipv4: (Option<IpAddr>, Option<IpAddr>),
    /// The IPv6 address before and after.
    pub ipv6: (Option<IpAddr>, Option<IpAddr>),
}

/// Points the A (or AAAA) records of a zone that hold `old` at `new` and marks the zone for its
/// next push. Returns how many records changed.
async fn repoint(
    conn: &mut PgConnection,
    zone_owner: Uuid,
    rtype: &str,
    old: IpAddr,
    new: IpAddr,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE dns_records r SET content = $4, updated_at = now()
         FROM dns_zones z
         WHERE z.domain_id = $1 AND r.zone_id = z.id AND r.rtype = $2 AND r.content = $3",
    )
    .bind(zone_owner)
    .bind(rtype)
    .bind(old.to_string())
    .bind(new.to_string())
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() > 0 {
        sqlx::query(
            "UPDATE dns_zones SET status = 'pending', last_error = NULL WHERE domain_id = $1",
        )
        .bind(zone_owner)
        .execute(&mut *conn)
        .await?;
    }
    Ok(done.rows_affected())
}

/// Chooses the addresses of these domains (and so of their subdomains) and points their zones
/// at them. All or none: on a refusal the caller rolls the transaction back.
///
/// # Errors
/// Database errors.
pub async fn assign(
    conn: &mut PgConnection,
    domain_ids: &[Uuid],
    ipv4: Choice,
    ipv6: Choice,
) -> Result<Result<Vec<Changed>, AssignRefusal>, sqlx::Error> {
    let mut changed = Vec::new();
    let mut touched_ips = Vec::new();
    for &domain_id in domain_ids {
        let row: Option<(String, String, Uuid)> = sqlx::query_as(
            "SELECT d.fqdn, d.kind, t.node_id FROM domains d JOIN tenants t ON t.id = d.tenant_id
             WHERE d.id = $1 FOR UPDATE OF d",
        )
        .bind(domain_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((fqdn, kind, node_id)) = row else {
            return Ok(Err(AssignRefusal::NoDomain(domain_id)));
        };
        if kind == "sub" {
            return Ok(Err(AssignRefusal::Subdomain(fqdn)));
        }
        for (family, choice) in [(4_i32, ipv4), (6, ipv6)] {
            if let Choice::Ip(ip) = choice {
                let found: Option<(bool, String)> = sqlx::query_as(
                    "SELECT enabled, host(address) FROM node_ips
                     WHERE id = $1 AND node_id = $2 AND family(address) = $3",
                )
                .bind(ip)
                .bind(node_id)
                .bind(family)
                .fetch_optional(&mut *conn)
                .await?;
                match found {
                    None => return Ok(Err(AssignRefusal::WrongIp(ip.to_string()))),
                    Some((false, address)) => return Ok(Err(AssignRefusal::Disabled(address))),
                    Some((true, _)) => touched_ips.push(ip),
                }
            }
        }
        let (old4, old6) = addresses_of(conn, domain_id).await?;
        let id_of = |c: Choice, column: &'static str| match c {
            Choice::Keep => (column, None, true),
            Choice::Main => (column, None, false),
            Choice::Ip(id) => (column, Some(id), false),
        };
        for (column, value, keep) in [id_of(ipv4, "ipv4_id"), id_of(ipv6, "ipv6_id")] {
            if keep {
                continue;
            }
            // The column names are fixed above, never from the caller.
            let sql = if column == "ipv4_id" {
                "UPDATE domains SET ipv4_id = $2
                 WHERE id = $1 OR (parent_domain_id = $1 AND kind = 'sub')"
            } else {
                "UPDATE domains SET ipv6_id = $2
                 WHERE id = $1 OR (parent_domain_id = $1 AND kind = 'sub')"
            };
            sqlx::query(sql)
                .bind(domain_id)
                .bind(value)
                .execute(&mut *conn)
                .await?;
        }
        let (new4, new6) = addresses_of(conn, domain_id).await?;
        let (old4, new4) = (old4.map(IpAddr::V4), new4.map(IpAddr::V4));
        let (old6, new6) = (old6.map(IpAddr::V6), new6.map(IpAddr::V6));
        if let (Some(o), Some(n)) = (old4, new4)
            && o != n
        {
            repoint(conn, domain_id, "A", o, n).await?;
        }
        if let (Some(o), Some(n)) = (old6, new6)
            && o != n
        {
            repoint(conn, domain_id, "AAAA", o, n).await?;
        }
        if old4 != new4 || old6 != new6 {
            changed.push(Changed {
                domain_id,
                fqdn,
                ipv4: (old4, new4),
                ipv6: (old6, new6),
            });
        }
    }
    // A dedicated address serves one account at most.
    for ip in touched_ips {
        let (dedicated, accounts, address): (bool, i64, String) = sqlx::query_as(
            "SELECT i.kind = 'dedicated',
                    (SELECT count(DISTINCT d.tenant_id) FROM domains d
                     WHERE d.ipv4_id = i.id OR d.ipv6_id = i.id),
                    host(i.address)
             FROM node_ips i WHERE i.id = $1",
        )
        .bind(ip)
        .fetch_one(&mut *conn)
        .await?;
        if dedicated && accounts > 1 {
            return Ok(Err(AssignRefusal::Dedicated(address)));
        }
    }
    Ok(Ok(changed))
}
