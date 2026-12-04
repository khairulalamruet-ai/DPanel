//! Moving a node from one address to another (T20.05): the address in the IP list, the node's
//! own record, and every A, AAAA and SPF (`ip4:` / `ip6:`) value in the zones of the node's
//! domains. The domains keep their choice (it names the row, which then holds the new address).
//!
//! The new address may already be in the list, found on an interface after the provider added
//! it: that entry is merged into the moved one (its interface, prefix and whether the panel puts
//! it on the interface are kept), unless it is a main address or domains are served on it.

use std::{collections::HashSet, net::IpAddr};

use sqlx::{PgConnection, types::Uuid};

/// Most addresses moved at once.
pub const MAX_MOVES: usize = 256;

/// One address to move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Move {
    /// The address now.
    pub from: IpAddr,
    /// The address after.
    pub to: IpAddr,
}

/// What moving one address touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    /// The address now.
    pub from: IpAddr,
    /// The address after.
    pub to: IpAddr,
    /// It is the node's main address of its family.
    pub is_main: bool,
    /// The node has reported the new address on one of its interfaces.
    pub to_on_server: bool,
    /// The new address is in the IP list already; that entry is merged into this one.
    pub to_listed: bool,
    /// The domains served on it.
    pub domains: i64,
    /// The accounts of those domains (at most 50 names).
    pub accounts: Vec<String>,
    /// A and AAAA records that hold it.
    pub records: i64,
    /// TXT records with it in an SPF value.
    pub spf_records: i64,
}

/// Why a move was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The node does not list this address.
    UnknownFrom(IpAddr),
    /// The new address is listed already and is a main address or serves domains.
    ToInUse(IpAddr),
    /// The two addresses are of different families.
    MixedFamilies(IpAddr),
    /// An address is moved twice, to itself, or two to the same one.
    Repeated(IpAddr),
}

/// The SPF token for an address.
fn spf(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => format!("ip4:{v4}"),
        IpAddr::V6(v6) => format!("ip6:{v6}"),
    }
}

/// A PostgreSQL pattern that finds the SPF token of an address as a whole word (not
/// `ip4:203.0.113.70` for `203.0.113.7`); a `/prefix` after it is kept.
pub(crate) fn spf_pattern(ip: IpAddr) -> String {
    format!("{}(?=[/\\s\"]|$)", spf(ip).replace('.', "\\."))
}

/// The entry of the new address, when it is listed already.
#[derive(Debug, Clone, Copy)]
struct Listed {
    id: Uuid,
    seen: bool,
}

/// What each move touches, with the listed entry of its new address (merged on apply).
async fn survey(
    conn: &mut PgConnection,
    node_id: Uuid,
    moves: &[Move],
) -> Result<Result<Vec<(Planned, Option<Listed>)>, Refusal>, sqlx::Error> {
    let mut seen_from = HashSet::new();
    let mut seen_to = HashSet::new();
    for m in moves {
        if m.from.is_ipv4() != m.to.is_ipv4() {
            return Ok(Err(Refusal::MixedFamilies(m.from)));
        }
        if !seen_from.insert(m.from) || !seen_to.insert(m.to) || m.from == m.to {
            return Ok(Err(Refusal::Repeated(m.from)));
        }
    }
    let mut out = Vec::with_capacity(moves.len());
    for m in moves {
        let row: Option<(Uuid, bool)> = sqlx::query_as(
            "SELECT id, is_main FROM node_ips WHERE node_id = $1 AND address = $2::text::inet",
        )
        .bind(node_id)
        .bind(m.from.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let Some((id, is_main)) = row else {
            return Ok(Err(Refusal::UnknownFrom(m.from)));
        };
        let to_row: Option<(Uuid, bool, bool, bool)> = sqlx::query_as(
            "SELECT i.id, i.last_seen_at IS NOT NULL, i.is_main,
                    EXISTS (SELECT 1 FROM domains d WHERE d.ipv4_id = i.id OR d.ipv6_id = i.id)
             FROM node_ips i WHERE i.node_id = $1 AND i.address = $2::text::inet",
        )
        .bind(node_id)
        .bind(m.to.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        // A new address that is moved itself (a swap) is not merged.
        let moved_too = seen_from.contains(&m.to);
        let listed = match to_row {
            Some(_) if moved_too => None,
            Some((_, _, main, used)) if main || used => {
                return Ok(Err(Refusal::ToInUse(m.to)));
            }
            Some((to_id, seen, _, _)) => Some(Listed { id: to_id, seen }),
            None => None,
        };
        let family = if m.from.is_ipv4() { 4 } else { 6 };
        let (domains, accounts): (i64, Vec<String>) = sqlx::query_as(
            "SELECT count(*), coalesce((array_agg(DISTINCT t.username))[1:50], '{}')
             FROM domains d JOIN tenants t ON t.id = d.tenant_id
             WHERE t.node_id = $1
               AND (CASE WHEN $3 = 4 THEN d.ipv4_id ELSE d.ipv6_id END = $2
                    OR ($4 AND CASE WHEN $3 = 4 THEN d.ipv4_id ELSE d.ipv6_id END IS NULL))",
        )
        .bind(node_id)
        .bind(id)
        .bind(family)
        .bind(is_main)
        .fetch_one(&mut *conn)
        .await?;
        let (records, spf_records): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE r.rtype IN ('A', 'AAAA') AND r.content = $2),
                    count(*) FILTER (WHERE r.rtype = 'TXT' AND r.content ~ $3)
             FROM dns_records r
             JOIN dns_zones z ON z.id = r.zone_id
             JOIN domains d ON d.id = z.domain_id
             JOIN tenants t ON t.id = d.tenant_id
             WHERE t.node_id = $1",
        )
        .bind(node_id)
        .bind(m.from.to_string())
        .bind(spf_pattern(m.from))
        .fetch_one(&mut *conn)
        .await?;
        out.push((
            Planned {
                from: m.from,
                to: m.to,
                is_main,
                to_on_server: listed.is_some_and(|l| l.seen)
                    || (moved_too && to_row.is_some_and(|(_, seen, _, _)| seen)),
                to_listed: listed.is_some(),
                domains,
                accounts,
                records,
                spf_records,
            },
            listed,
        ));
    }
    Ok(Ok(out))
}

/// A placeholder address for the `i`th move, so swaps do not collide on the way.
fn hold(m: &Move, i: usize) -> String {
    if m.from.is_ipv4() {
        format!("0.0.{}.{}", i / 256, i % 256)
    } else {
        format!("100::{i:x}")
    }
}

/// Moves the addresses and returns what was done, with the ids of the zones
/// that changed (they are set to be pushed again). All or none: the caller runs it in a
/// transaction and rolls back on a refusal (or to show what it would do).
///
/// # Errors
/// Database errors.
pub async fn apply(
    conn: &mut PgConnection,
    node_id: Uuid,
    moves: &[Move],
) -> Result<Result<(Vec<Planned>, Vec<Uuid>), Refusal>, sqlx::Error> {
    let surveyed = match survey(conn, node_id, moves).await? {
        Ok(p) => p,
        Err(r) => return Ok(Err(r)),
    };
    // The IP list: through a placeholder first, then the new address. A listed new address is
    // merged: its interface, prefix and configuration go to the moved entry.
    for (i, m) in moves.iter().enumerate() {
        sqlx::query(
            "UPDATE node_ips SET address = $3::text::inet, config_error = NULL
             WHERE node_id = $1 AND address = $2::text::inet",
        )
        .bind(node_id)
        .bind(m.from.to_string())
        .bind(hold(m, i))
        .execute(&mut *conn)
        .await?;
    }
    for (i, (m, (_, listed))) in moves.iter().zip(&surveyed).enumerate() {
        let merged: Option<(Option<String>, i16, bool, Option<f64>)> =
            match listed {
                Some(l) => sqlx::query_as(
                    "DELETE FROM node_ips WHERE id = $1
                     RETURNING interface, prefix, configured, extract(epoch FROM last_seen_at)::float8",
                )
                .bind(l.id)
                .fetch_optional(&mut *conn)
                .await?,
                None => None,
            };
        match merged {
            Some((interface, prefix, configured, seen)) => {
                sqlx::query(
                    "UPDATE node_ips SET address = $3::text::inet,
                         interface = coalesce($4, interface), prefix = $5,
                         configured = configured OR $6, last_seen_at = to_timestamp($7)
                     WHERE node_id = $1 AND address = $2::text::inet",
                )
                .bind(node_id)
                .bind(hold(m, i))
                .bind(m.to.to_string())
                .bind(interface)
                .bind(prefix)
                .bind(configured)
                .bind(seen)
                .execute(&mut *conn)
                .await?;
            }
            None => {
                sqlx::query(
                    "UPDATE node_ips SET address = $3::text::inet, last_seen_at = NULL
                     WHERE node_id = $1 AND address = $2::text::inet",
                )
                .bind(node_id)
                .bind(hold(m, i))
                .bind(m.to.to_string())
                .execute(&mut *conn)
                .await?;
            }
        }
    }
    // The node's own record.
    for m in moves {
        sqlx::query(
            "UPDATE nodes SET public_ip = $3::text::inet WHERE id = $1 AND host(public_ip) = $2",
        )
        .bind(node_id)
        .bind(m.from.to_string())
        .bind(m.to.to_string())
        .execute(&mut *conn)
        .await?;
    }
    // The zones: every record of the node's domains that holds an old address, first to a mark
    // (for swaps), then to the new address.
    let mut zones: HashSet<Uuid> = HashSet::new();
    let marks: Vec<String> = (0..moves.len())
        .map(|i| format!("\u{1}bpmove{i}\u{1}"))
        .collect();
    for (m, mark) in moves.iter().zip(&marks) {
        let touched: Vec<(Uuid,)> = sqlx::query_as(
            "UPDATE dns_records r SET
                 content = CASE WHEN r.rtype = 'TXT'
                                THEN regexp_replace(r.content, $3, $4, 'g')
                                ELSE $4 END
             FROM dns_zones z, domains d, tenants t
             WHERE z.id = r.zone_id AND d.id = z.domain_id AND t.id = d.tenant_id
               AND t.node_id = $1
               AND ((r.rtype IN ('A', 'AAAA') AND r.content = $2)
                    OR (r.rtype = 'TXT' AND r.content ~ $3))
             RETURNING r.zone_id",
        )
        .bind(node_id)
        .bind(m.from.to_string())
        .bind(spf_pattern(m.from))
        .bind(mark)
        .fetch_all(&mut *conn)
        .await?;
        zones.extend(touched.into_iter().map(|(z,)| z));
    }
    let zone_ids: Vec<Uuid> = zones.into_iter().collect();
    for (m, mark) in moves.iter().zip(&marks) {
        // A record that already holds the new address at the same name makes the moved one a
        // repeat: it goes.
        sqlx::query(
            "DELETE FROM dns_records r
             WHERE r.zone_id = ANY($1) AND r.rtype IN ('A', 'AAAA') AND r.content = $2
               AND EXISTS (SELECT 1 FROM dns_records o
                           WHERE o.zone_id = r.zone_id AND o.name = r.name
                             AND o.rtype = r.rtype AND o.content = $3)",
        )
        .bind(&zone_ids)
        .bind(mark)
        .bind(m.to.to_string())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE dns_records SET
                 content = CASE WHEN rtype = 'TXT' THEN replace(content, $2, $4) ELSE $3 END
             WHERE zone_id = ANY($1) AND strpos(content, $2) > 0",
        )
        .bind(&zone_ids)
        .bind(mark)
        .bind(m.to.to_string())
        .bind(spf(m.to))
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query("UPDATE dns_zones SET status = 'pending', last_error = NULL WHERE id = ANY($1)")
        .bind(&zone_ids)
        .execute(&mut *conn)
        .await?;
    Ok(Ok((
        surveyed.into_iter().map(|(p, _)| p).collect(),
        zone_ids,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spf_pattern_is_a_whole_word() {
        assert_eq!(
            spf_pattern(IpAddr::from([203, 0, 113, 7])),
            "ip4:203\\.0\\.113\\.7(?=[/\\s\"]|$)"
        );
        assert_eq!(
            spf(IpAddr::from([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1])),
            "ip6:2001:db8::1"
        );
    }
}
