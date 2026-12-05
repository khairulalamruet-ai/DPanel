//! A node's host name in a zone of the panel (T21.04): its A and AAAA records point to the
//! node's main addresses.
//!
//! Only a zone the panel has is written; the record's name is the host name relative to the
//! closest such zone (`server1` in `example.com`, `@` when the host name is the zone's name).
//! A record of the host name with another address is replaced; a CNAME there is left alone and
//! reported. With "follow" on, a new host name gets the records and the old name loses the ones
//! that pointed to the node.

use std::net::{Ipv4Addr, Ipv6Addr};

use sqlx::{PgConnection, types::Uuid};

/// The TTL of a record this writes.
const TTL: i32 = 3600;

/// The zone of the panel a host name falls in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostZone {
    /// The zone's id.
    pub zone_id: Uuid,
    /// The zone's name.
    pub zone: String,
    /// The host name relative to it (`@` for the zone's own name).
    pub record_name: String,
}

/// The host name's records in its zone now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Current {
    /// A records.
    pub a: Vec<String>,
    /// AAAA records.
    pub aaaa: Vec<String>,
    /// A CNAME is there (no address record can be).
    pub cname: bool,
}

/// What writing the records did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Written (or already right): the zone, and whether anything changed.
    Written {
        /// The zone.
        zone: HostZone,
        /// Records were added or replaced; the zone is pushed again.
        changed: bool,
    },
    /// No zone of the panel holds the host name.
    NoZone,
    /// The node has no main address.
    NoAddress,
    /// The host name is a CNAME in its zone.
    Cname(HostZone),
}

/// The closest zone of the panel that holds `fqdn`, any account's.
///
/// # Errors
/// Database errors.
pub async fn zone_for(
    conn: &mut PgConnection,
    fqdn: &str,
) -> Result<Option<HostZone>, sqlx::Error> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT id, name FROM dns_zones
         WHERE name = $1 OR right($1, length(name) + 1) = '.' || name
         ORDER BY length(name) DESC LIMIT 1",
    )
    .bind(fqdn)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(zone_id, zone)| {
        let record_name = if fqdn == zone {
            "@".to_owned()
        } else {
            fqdn[..fqdn.len() - zone.len() - 1].to_owned()
        };
        HostZone {
            zone_id,
            zone,
            record_name,
        }
    }))
}

/// The host name's address records (and whether it is a CNAME) in its zone.
///
/// # Errors
/// Database errors.
pub async fn current(conn: &mut PgConnection, zone: &HostZone) -> Result<Current, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT rtype, content FROM dns_records
         WHERE zone_id = $1 AND name = $2 AND rtype IN ('A', 'AAAA', 'CNAME')
         ORDER BY rtype, content",
    )
    .bind(zone.zone_id)
    .bind(&zone.record_name)
    .fetch_all(conn)
    .await?;
    let mut out = Current::default();
    for (rtype, content) in rows {
        match rtype.as_str() {
            "A" => out.a.push(content),
            "AAAA" => out.aaaa.push(content),
            _ => out.cname = true,
        }
    }
    Ok(out)
}

/// A node's host name, if it has one.
///
/// # Errors
/// Database errors.
pub async fn hostname(pool: &sqlx::PgPool, node_id: Uuid) -> Result<Option<String>, sqlx::Error> {
    let name: Option<Option<String>> =
        sqlx::query_scalar("SELECT hostname FROM nodes WHERE id = $1")
            .bind(node_id)
            .fetch_optional(pool)
            .await?;
    Ok(name.flatten())
}

/// Whether the host name records follow a new host name.
///
/// # Errors
/// Database errors.
pub async fn follows(conn: &mut PgConnection, node_id: Uuid) -> Result<bool, sqlx::Error> {
    let on: Option<bool> =
        sqlx::query_scalar("SELECT hostname_record_follow FROM nodes WHERE id = $1")
            .bind(node_id)
            .fetch_optional(conn)
            .await?;
    Ok(on.unwrap_or(false))
}

/// Turns following on or off.
///
/// # Errors
/// Database errors.
pub async fn set_follow(
    conn: &mut PgConnection,
    node_id: Uuid,
    on: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE nodes SET hostname_record_follow = $2 WHERE id = $1")
        .bind(node_id)
        .bind(on)
        .execute(conn)
        .await?;
    Ok(())
}

async fn mark_changed(conn: &mut PgConnection, zone_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE dns_zones SET status = 'pending', last_error = NULL WHERE id = $1")
        .bind(zone_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Points `fqdn`'s A and AAAA records in its panel zone to the node's main addresses. A family
/// the node has no main address of is left as it is.
///
/// # Errors
/// Database errors.
pub async fn write(
    conn: &mut PgConnection,
    node_id: Uuid,
    fqdn: &str,
) -> Result<Outcome, sqlx::Error> {
    let Some(zone) = zone_for(conn, fqdn).await? else {
        return Ok(Outcome::NoZone);
    };
    let (v4, v6): (Option<Ipv4Addr>, Option<Ipv6Addr>) =
        crate::node_ips::main_addresses(conn, node_id).await?;
    if v4.is_none() && v6.is_none() {
        return Ok(Outcome::NoAddress);
    }
    let now = current(conn, &zone).await?;
    if now.cname {
        return Ok(Outcome::Cname(zone));
    }
    let mut changed = false;
    for (rtype, want, have) in [
        ("A", v4.map(|a| a.to_string()), &now.a),
        ("AAAA", v6.map(|a| a.to_string()), &now.aaaa),
    ] {
        let Some(want) = want else { continue };
        if have.len() == 1 && have[0] == want {
            continue;
        }
        sqlx::query("DELETE FROM dns_records WHERE zone_id = $1 AND name = $2 AND rtype = $3")
            .bind(zone.zone_id)
            .bind(&zone.record_name)
            .bind(rtype)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "INSERT INTO dns_records (zone_id, name, rtype, content, ttl) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(zone.zone_id)
        .bind(&zone.record_name)
        .bind(rtype)
        .bind(&want)
        .bind(TTL)
        .execute(&mut *conn)
        .await?;
        changed = true;
    }
    if changed {
        mark_changed(conn, zone.zone_id).await?;
    }
    Ok(Outcome::Written { zone, changed })
}

/// Removes `fqdn`'s A and AAAA records that point to the node's main addresses (an old host
/// name's). Records with other addresses stay. Returns the zone if any were removed.
///
/// # Errors
/// Database errors.
pub async fn remove(
    conn: &mut PgConnection,
    node_id: Uuid,
    fqdn: &str,
) -> Result<Option<String>, sqlx::Error> {
    let Some(zone) = zone_for(conn, fqdn).await? else {
        return Ok(None);
    };
    let (v4, v6) = crate::node_ips::main_addresses(conn, node_id).await?;
    let ours: Vec<String> = v4
        .map(|a| a.to_string())
        .into_iter()
        .chain(v6.map(|a| a.to_string()))
        .collect();
    let gone = sqlx::query(
        "DELETE FROM dns_records
         WHERE zone_id = $1 AND name = $2 AND rtype IN ('A', 'AAAA') AND content = ANY($3)",
    )
    .bind(zone.zone_id)
    .bind(&zone.record_name)
    .bind(&ours)
    .execute(&mut *conn)
    .await?;
    if gone.rows_affected() == 0 {
        return Ok(None);
    }
    mark_changed(conn, zone.zone_id).await?;
    Ok(Some(zone.zone))
}
