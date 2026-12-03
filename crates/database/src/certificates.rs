//! The `certificates` table (T05.16).

use sqlx::{PgConnection, PgPool, types::Uuid};

/// A domain's certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Certificate {
    /// The domain.
    pub domain_id: Uuid,
    /// `acme` or `custom`.
    pub kind: String,
    /// Who issued it.
    pub issuer: String,
    /// Valid from (Unix seconds).
    pub not_before: i64,
    /// Valid until (Unix seconds).
    pub not_after: i64,
    /// When a node last reported it (Unix seconds).
    pub last_seen_at: i64,
    /// The kind of its key (`p256`, `rsa2048`...), if known.
    pub key_type: Option<String>,
    /// The names it covers.
    pub names: Vec<String>,
}

/// A certificate that is about to expire and has not been announced yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expiring {
    /// The domain.
    pub domain_id: Uuid,
    /// Its tenant.
    pub tenant_id: Uuid,
    /// The domain's name.
    pub fqdn: String,
    /// Valid until (Unix seconds).
    pub not_after: i64,
}

/// What a node reported for one name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reported<'a> {
    /// The name.
    pub host: &'a str,
    /// Who issued it.
    pub issuer: &'a str,
    /// Valid from (Unix seconds).
    pub not_before: i64,
    /// Valid until (Unix seconds).
    pub not_after: i64,
    /// The kind of its key, if known.
    pub key_type: Option<&'a str>,
    /// The names it covers.
    pub names: &'a [String],
}

/// Keeps what a node reported: for each name that is a domain of a tenant on
/// that node, the latest certificate. A custom certificate is never replaced by a
/// report; a renewed one (another end date) is announced again when it nears its
/// end. Returns how many domains were updated.
///
/// # Errors
/// Database errors.
pub async fn record_reported(
    conn: &mut PgConnection,
    node_id: Uuid,
    items: &[Reported<'_>],
) -> Result<usize, sqlx::Error> {
    let mut updated = 0;
    for item in items {
        if item.not_after <= item.not_before {
            continue;
        }
        let done = sqlx::query!(
            r#"INSERT INTO certificates (domain_id, kind, issuer, not_before, not_after, source_node_id,
                                        key_type, names)
               SELECT d.id, 'acme', $2, to_timestamp($3::bigint), to_timestamp($4::bigint), $5, $6, $7
               FROM domains d JOIN tenants t ON t.id = d.tenant_id
               WHERE d.fqdn = $1 AND t.node_id = $5 AND d.auto_ssl
               ON CONFLICT (domain_id) DO UPDATE
               SET issuer = EXCLUDED.issuer,
                   not_before = EXCLUDED.not_before,
                   not_after = EXCLUDED.not_after,
                   key_type = EXCLUDED.key_type,
                   names = EXCLUDED.names,
                   source_node_id = EXCLUDED.source_node_id,
                   last_seen_at = now(),
                   expiry_notified_at = CASE
                       WHEN certificates.not_after IS DISTINCT FROM EXCLUDED.not_after THEN NULL
                       ELSE certificates.expiry_notified_at END
               WHERE certificates.kind = 'acme'"#,
            item.host,
            item.issuer,
            item.not_before,
            item.not_after,
            node_id,
            item.key_type.filter(|k| k.len() <= 16 && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
            &item.names.iter().take(100).cloned().collect::<Vec<_>>(),
        )
        .execute(&mut *conn)
        .await?;
        updated += usize::try_from(done.rows_affected()).unwrap_or(0);
    }
    Ok(updated)
}

/// A domain's certificate, if it has one.
///
/// # Errors
/// Database errors.
pub async fn of_domain(pool: &PgPool, domain_id: Uuid) -> Result<Option<Certificate>, sqlx::Error> {
    sqlx::query_as!(
        Certificate,
        r#"SELECT domain_id, kind, issuer,
                  extract(epoch FROM not_before)::bigint AS "not_before!",
                  extract(epoch FROM not_after)::bigint AS "not_after!",
                  extract(epoch FROM last_seen_at)::bigint AS "last_seen_at!",
                  key_type, names
           FROM certificates WHERE domain_id = $1"#,
        domain_id,
    )
    .fetch_optional(pool)
    .await
}

/// Certificates that end within `days` days (or already have), whose owners have
/// not been told, soonest first. Domains of tenants that are being deleted or
/// failed are left out: nobody is waiting for those.
///
/// # Errors
/// Database errors.
pub async fn expiring(
    conn: &mut PgConnection,
    days: i32,
    limit: i64,
) -> Result<Vec<Expiring>, sqlx::Error> {
    sqlx::query_as!(
        Expiring,
        r#"SELECT c.domain_id, d.tenant_id, d.fqdn,
                  extract(epoch FROM c.not_after)::bigint AS "not_after!"
           FROM certificates c
           JOIN domains d ON d.id = c.domain_id
           JOIN tenants t ON t.id = d.tenant_id
           WHERE c.expiry_notified_at IS NULL
             AND c.not_after < now() + make_interval(days => $1)
             AND t.status IN ('active', 'suspended')
           ORDER BY c.not_after, c.domain_id
           LIMIT $2
           FOR UPDATE OF c SKIP LOCKED"#,
        days,
        limit,
    )
    .fetch_all(conn)
    .await
}

/// Records that the owners were told about a certificate's end.
///
/// # Errors
/// Database errors.
pub async fn mark_notified(conn: &mut PgConnection, domain_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE certificates SET expiry_notified_at = now() WHERE domain_id = $1",
        domain_id,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// What an uploaded certificate is stored as. The key is already sealed.
#[derive(Debug, Clone)]
pub struct NewCustom<'a> {
    /// The domain.
    pub domain_id: Uuid,
    /// Issuer of the first certificate.
    pub issuer: &'a str,
    /// Valid from (Unix seconds).
    pub not_before: i64,
    /// Valid until (Unix seconds).
    pub not_after: i64,
    /// The certificates, PEM.
    pub chain_pem: &'a str,
    /// The private key, sealed.
    pub private_key_enc: &'a [u8],
    /// Who uploaded it.
    pub uploaded_by: Uuid,
    /// The kind of its key, if known.
    pub key_type: Option<&'a str>,
    /// The names it covers.
    pub names: &'a [String],
}

/// Stores an uploaded certificate for a domain, replacing whatever it had.
///
/// # Errors
/// Database errors.
pub async fn set_custom(conn: &mut PgConnection, new: &NewCustom<'_>) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO certificates
             (domain_id, kind, issuer, not_before, not_after, chain_pem, private_key_enc, uploaded_by,
              key_type, names)
         VALUES ($1, 'custom', $2, to_timestamp($3::bigint), to_timestamp($4::bigint), $5, $6, $7, $8, $9)
         ON CONFLICT (domain_id) DO UPDATE
         SET kind = 'custom', issuer = EXCLUDED.issuer, not_before = EXCLUDED.not_before,
             key_type = EXCLUDED.key_type, names = EXCLUDED.names,
             not_after = EXCLUDED.not_after, chain_pem = EXCLUDED.chain_pem,
             private_key_enc = EXCLUDED.private_key_enc, uploaded_by = EXCLUDED.uploaded_by,
             source_node_id = NULL, last_seen_at = now(), expiry_notified_at = NULL",
        new.domain_id,
        new.issuer,
        new.not_before,
        new.not_after,
        new.chain_pem,
        new.private_key_enc,
        new.uploaded_by,
        new.key_type,
        new.names,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Removes an uploaded certificate (the web server then gets its own again).
/// Returns whether there was one.
///
/// # Errors
/// Database errors.
pub async fn remove_custom(conn: &mut PgConnection, domain_id: Uuid) -> Result<bool, sqlx::Error> {
    let done = sqlx::query!(
        "DELETE FROM certificates WHERE domain_id = $1 AND kind = 'custom'",
        domain_id,
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// A domain's uploaded certificate with its sealed key, for sending to its node.
#[derive(Debug, Clone)]
pub struct CustomMaterial {
    /// The certificates, PEM.
    pub chain_pem: String,
    /// The private key, sealed.
    pub private_key_enc: Vec<u8>,
}

/// The uploaded certificate of a domain, if it has one.
///
/// # Errors
/// Database errors.
pub async fn custom_material(
    pool: &PgPool,
    domain_id: Uuid,
) -> Result<Option<CustomMaterial>, sqlx::Error> {
    let row = sqlx::query!(
        "SELECT chain_pem, private_key_enc FROM certificates WHERE domain_id = $1 AND kind = 'custom'",
        domain_id,
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|r| {
        Some(CustomMaterial {
            chain_pem: r.chain_pem?,
            private_key_enc: r.private_key_enc?,
        })
    }))
}

/// An uploaded certificate of a tenant, without its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantCustom {
    /// Name of the domain, lower-case ASCII.
    pub fqdn: String,
    /// The certificates, PEM.
    pub chain_pem: String,
}

/// The uploaded certificates of a tenant's domains, by name.
///
/// # Errors
/// Database errors.
pub async fn custom_of_tenant(
    pool: &PgPool,
    tenant_id: Uuid,
) -> Result<Vec<TenantCustom>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT d.fqdn, c.chain_pem AS "chain_pem!"
           FROM certificates c JOIN domains d ON d.id = c.domain_id
           WHERE d.tenant_id = $1 AND c.kind = 'custom' AND c.chain_pem IS NOT NULL
           ORDER BY d.fqdn
           LIMIT 200"#,
        tenant_id,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| TenantCustom {
            fqdn: r.fqdn,
            chain_pem: r.chain_pem,
        })
        .collect())
}

/// The sealed key of the uploaded certificate for `fqdn` of the tenant named
/// `username`, with the domain id it was sealed for.
///
/// # Errors
/// Database errors.
pub async fn custom_key_of(
    pool: &PgPool,
    username: &str,
    fqdn: &str,
) -> Result<Option<(Uuid, Vec<u8>)>, sqlx::Error> {
    let row = sqlx::query!(
        r#"SELECT d.id AS domain_id, c.private_key_enc AS "key!"
           FROM certificates c
           JOIN domains d ON d.id = c.domain_id
           JOIN tenants t ON t.id = d.tenant_id
           WHERE t.username = $1 AND d.fqdn = $2 AND c.kind = 'custom'
             AND c.private_key_enc IS NOT NULL"#,
        username,
        fqdn,
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| (r.domain_id, r.key)))
}

/// What an uploaded certificate's key is sealed to: that domain's certificate and
/// nothing else, so a sealed key moved to another row does not open.
#[must_use]
pub fn key_context(domain_id: Uuid) -> Vec<u8> {
    format!("certificate-key:{domain_id}").into_bytes()
}

/// One domain in the SSL overview: the domain, whose it is, and its certificate if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewRow {
    /// The domain.
    pub domain_id: Uuid,
    /// Its name.
    pub fqdn: String,
    /// `primary`, `addon`, `sub` or `alias`.
    pub domain_kind: String,
    /// `active` or `suspended`.
    pub domain_status: String,
    /// The hosting account's system name.
    pub tenant_username: String,
    /// The node the account is on.
    pub node_id: Uuid,
    /// Whether the web server gets a certificate for it.
    pub auto_ssl: bool,
    /// The certificate, if any.
    pub certificate: Option<Certificate>,
}

/// Which certificates the overview shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OverviewFilter<'a> {
    /// Text to find in the domain's name.
    pub search: Option<&'a str>,
    /// Only this state: `none`, `valid`, `expiring` or `expired`.
    pub state: Option<&'a str>,
    /// Only this kind: `acme` or `custom`.
    pub kind: Option<&'a str>,
    /// How many days before its end a certificate is `expiring`.
    pub expiring_days: i32,
}

/// Every domain of an account that has its containers (`active` or `suspended`), by name, with
/// its certificate; and how many match in all.
///
/// # Errors
/// Database errors.
pub async fn overview(
    pool: &PgPool,
    filter: &OverviewFilter<'_>,
    limit: i64,
    offset: i64,
) -> Result<(Vec<OverviewRow>, i64), sqlx::Error> {
    let pattern = filter.search.map(crate::domains::like_pattern);
    let total = sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!"
           FROM domains d
           JOIN tenants t ON t.id = d.tenant_id
           LEFT JOIN certificates c ON c.domain_id = d.id
           WHERE t.status IN ('active', 'suspended')
             AND ($1::text IS NULL OR d.fqdn ILIKE $1)
             AND ($2::text IS NULL OR c.kind = $2)
             AND ($3::text IS NULL OR $3 = CASE
                     WHEN c.domain_id IS NULL THEN 'none'
                     WHEN c.not_after <= now() THEN 'expired'
                     WHEN c.not_after < now() + make_interval(days => $4) THEN 'expiring'
                     ELSE 'valid' END)"#,
        pattern,
        filter.kind,
        filter.state,
        filter.expiring_days,
    )
    .fetch_one(pool)
    .await?;
    let rows = sqlx::query!(
        r#"SELECT d.id, d.fqdn, d.kind AS domain_kind, d.status AS domain_status,
                  t.username, t.node_id, d.auto_ssl,
                  c.kind AS "cert_kind?", c.issuer AS "issuer?",
                  extract(epoch FROM c.not_before)::bigint AS not_before,
                  extract(epoch FROM c.not_after)::bigint AS not_after,
                  extract(epoch FROM c.last_seen_at)::bigint AS last_seen_at,
                  c.key_type AS "key_type?", c.names AS "names?"
           FROM domains d
           JOIN tenants t ON t.id = d.tenant_id
           LEFT JOIN certificates c ON c.domain_id = d.id
           WHERE t.status IN ('active', 'suspended')
             AND ($1::text IS NULL OR d.fqdn ILIKE $1)
             AND ($2::text IS NULL OR c.kind = $2)
             AND ($3::text IS NULL OR $3 = CASE
                     WHEN c.domain_id IS NULL THEN 'none'
                     WHEN c.not_after <= now() THEN 'expired'
                     WHEN c.not_after < now() + make_interval(days => $4) THEN 'expiring'
                     ELSE 'valid' END)
           ORDER BY d.fqdn, d.id
           LIMIT $5 OFFSET $6"#,
        pattern,
        filter.kind,
        filter.state,
        filter.expiring_days,
        limit,
        offset,
    )
    .fetch_all(pool)
    .await?;
    let items = rows
        .into_iter()
        .map(|r| {
            let certificate = match (
                r.cert_kind,
                r.issuer,
                r.not_before,
                r.not_after,
                r.last_seen_at,
            ) {
                (
                    Some(kind),
                    Some(issuer),
                    Some(not_before),
                    Some(not_after),
                    Some(last_seen_at),
                ) => Some(Certificate {
                    domain_id: r.id,
                    kind,
                    issuer,
                    not_before,
                    not_after,
                    last_seen_at,
                    key_type: r.key_type,
                    names: r.names.unwrap_or_default(),
                }),
                _ => None,
            };
            OverviewRow {
                domain_id: r.id,
                fqdn: r.fqdn,
                domain_kind: r.domain_kind,
                domain_status: r.domain_status,
                tenant_username: r.username,
                node_id: r.node_id,
                auto_ssl: r.auto_ssl,
                certificate,
            }
        })
        .collect();
    Ok((items, total))
}

/// A domain whose certificate an administrator acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The domain.
    pub domain_id: Uuid,
    /// Its name.
    pub fqdn: String,
    /// The node its account is on.
    pub node_id: Uuid,
    /// Whether the web server gets a certificate for it.
    pub auto_ssl: bool,
    /// `custom` when it has an uploaded certificate.
    pub kind: Option<String>,
}

/// The domains among `ids` whose accounts have their containers (`active` or `suspended`).
///
/// # Errors
/// Database errors.
pub async fn targets(pool: &PgPool, ids: &[Uuid]) -> Result<Vec<Target>, sqlx::Error> {
    sqlx::query_as!(
        Target,
        r#"SELECT d.id AS domain_id, d.fqdn, t.node_id, d.auto_ssl, c.kind AS "kind?"
           FROM domains d
           JOIN tenants t ON t.id = d.tenant_id
           LEFT JOIN certificates c ON c.domain_id = d.id
           WHERE d.id = ANY($1) AND t.status IN ('active', 'suspended')
           ORDER BY d.fqdn"#,
        ids,
    )
    .fetch_all(pool)
    .await
}

/// Active domains of active accounts, with automatic SSL, that have no certificate or one that
/// has ended (at most `limit`): what "install everywhere" asks the web servers for.
///
/// # Errors
/// Database errors.
pub async fn missing(pool: &PgPool, limit: i64) -> Result<Vec<Target>, sqlx::Error> {
    sqlx::query_as!(
        Target,
        r#"SELECT d.id AS domain_id, d.fqdn, t.node_id, d.auto_ssl, c.kind AS "kind?"
           FROM domains d
           JOIN tenants t ON t.id = d.tenant_id
           LEFT JOIN certificates c ON c.domain_id = d.id
           WHERE t.status = 'active' AND d.status = 'active' AND d.auto_ssl
             AND (c.domain_id IS NULL OR (c.kind = 'acme' AND c.not_after <= now()))
           ORDER BY d.fqdn
           LIMIT $1"#,
        limit,
    )
    .fetch_all(pool)
    .await
}

/// Turns automatic SSL on or off for the domains among `ids`; turning it off also forgets the
/// automatic certificate they had (an uploaded one stays). Returns the domains that changed.
///
/// # Errors
/// Database errors.
pub async fn set_auto_ssl(
    conn: &mut PgConnection,
    ids: &[Uuid],
    enabled: bool,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    let changed = sqlx::query!(
        "UPDATE domains SET auto_ssl = $2 WHERE id = ANY($1) AND auto_ssl <> $2 RETURNING id, fqdn",
        ids,
        enabled,
    )
    .fetch_all(&mut *conn)
    .await?;
    let changed: Vec<(Uuid, String)> = changed.into_iter().map(|r| (r.id, r.fqdn)).collect();
    if !enabled {
        let gone: Vec<Uuid> = changed.iter().map(|c| c.0).collect();
        sqlx::query!(
            "DELETE FROM certificates WHERE domain_id = ANY($1) AND kind = 'acme'",
            &gone,
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(changed)
}
