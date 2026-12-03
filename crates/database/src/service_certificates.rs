//! The `service_certificates` table (T05.24): the certificate an administrator chose for each
//! service of a node (the panel's own names, the mail server, the file server), whether the node
//! has it, and what the node last reported.

use sqlx::{PgConnection, PgPool, types::Uuid};

/// One service of one node.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ServiceCertificate {
    /// The node.
    pub node_id: Uuid,
    /// `panel`, `mail` or `ftp`.
    pub service: String,
    /// What was chosen: `automatic`, `custom` or `self_signed` (none: the node's default).
    pub source: Option<String>,
    /// The name chosen for it.
    pub host: Option<String>,
    /// The uploaded chain, when `custom`.
    pub chain_pem: Option<String>,
    /// Raised on every choice.
    pub version: i32,
    /// The version the node has carried out (or refused).
    pub applied_version: i32,
    /// Why the node refused the applied version.
    pub error: Option<String>,
    /// What the node says the service has: where it came from.
    pub reported_source: Option<String>,
    /// The name it reported.
    pub reported_host: Option<String>,
    /// Who issued the certificate the service has.
    pub issuer: Option<String>,
    /// Valid from (Unix seconds).
    pub not_before: Option<i64>,
    /// Valid until (Unix seconds).
    pub not_after: Option<i64>,
    /// The kind of its key.
    pub key_type: Option<String>,
    /// The names it covers.
    pub names: Vec<String>,
    /// Why the node could not put the chosen certificate in place yet.
    pub reported_error: Option<String>,
    /// When the node last reported (Unix seconds).
    pub reported_at: Option<i64>,
}

/// The rows of one node.
///
/// # Errors
/// Database errors.
pub async fn of_node(pool: &PgPool, node_id: Uuid) -> Result<Vec<ServiceCertificate>, sqlx::Error> {
    sqlx::query_as(
        "SELECT node_id, service, source, host, chain_pem, version, applied_version, error,
                reported_source, reported_host, issuer,
                extract(epoch FROM not_before)::bigint AS not_before,
                extract(epoch FROM not_after)::bigint AS not_after,
                key_type, names, reported_error,
                extract(epoch FROM reported_at)::bigint AS reported_at
         FROM service_certificates WHERE node_id = $1 ORDER BY service",
    )
    .bind(node_id)
    .fetch_all(pool)
    .await
}

/// A choice for one service.
#[derive(Clone, PartialEq, Eq)]
pub struct Choice<'a> {
    /// The node.
    pub node_id: Uuid,
    /// `panel`, `mail` or `ftp`.
    pub service: &'a str,
    /// `automatic`, `custom` or `self_signed`.
    pub source: &'a str,
    /// The name, when it has one.
    pub host: Option<&'a str>,
    /// The uploaded chain, when `custom`.
    pub chain_pem: Option<&'a str>,
    /// Its key, sealed with [`key_context`].
    pub private_key_enc: Option<&'a [u8]>,
}

/// Keeps a choice and raises the version, so the node is told. Returns the new version.
///
/// # Errors
/// Database errors (a choice the table's checks refuse).
pub async fn choose(conn: &mut PgConnection, choice: &Choice<'_>) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO service_certificates
             (node_id, service, source, host, chain_pem, private_key_enc, version)
         VALUES ($1, $2, $3, $4, $5, $6, 1)
         ON CONFLICT (node_id, service) DO UPDATE SET
             source = EXCLUDED.source, host = EXCLUDED.host, chain_pem = EXCLUDED.chain_pem,
             private_key_enc = EXCLUDED.private_key_enc,
             version = service_certificates.version + 1, error = NULL, changed_at = now()
         RETURNING version",
    )
    .bind(choice.node_id)
    .bind(choice.service)
    .bind(choice.source)
    .bind(choice.host)
    .bind(choice.chain_pem)
    .bind(choice.private_key_enc)
    .fetch_one(conn)
    .await
}

/// A choice the node has not carried out yet.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Pending {
    /// The node.
    pub node_id: Uuid,
    /// The service.
    pub service: String,
    /// `automatic`, `custom` or `self_signed`.
    pub source: String,
    /// The name.
    pub host: Option<String>,
    /// The uploaded chain.
    pub chain_pem: Option<String>,
    /// The version to send.
    pub version: i32,
}

/// The choices of these nodes that are ahead of what the node has.
///
/// # Errors
/// Database errors.
pub async fn pending(pool: &PgPool, nodes: &[Uuid]) -> Result<Vec<Pending>, sqlx::Error> {
    sqlx::query_as(
        "SELECT node_id, service, source, host, chain_pem, version
         FROM service_certificates
         WHERE node_id = ANY($1) AND source IS NOT NULL AND version > applied_version
         ORDER BY node_id, service",
    )
    .bind(nodes)
    .fetch_all(pool)
    .await
}

/// Records that the node carried out `version` (or refused it, with why).
///
/// # Errors
/// Database errors.
pub async fn applied(
    pool: &PgPool,
    node_id: Uuid,
    service: &str,
    version: i32,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    let error = error.map(|e| e.chars().take(500).collect::<String>());
    sqlx::query(
        "UPDATE service_certificates
         SET applied_version = greatest(applied_version, $3), error = $4
         WHERE node_id = $1 AND service = $2 AND version = $3",
    )
    .bind(node_id)
    .bind(service)
    .bind(version)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// What a node reported for one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reported<'a> {
    /// The service.
    pub service: &'a str,
    /// Where its certificate came from.
    pub source: &'a str,
    /// The name.
    pub host: Option<&'a str>,
    /// The certificate it has (none: it has none).
    pub certificate: Option<ReportedCertificate<'a>>,
    /// Why the chosen one is not in place.
    pub error: Option<&'a str>,
}

/// The certificate a service has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedCertificate<'a> {
    /// Who issued it.
    pub issuer: &'a str,
    /// Valid from (Unix seconds).
    pub not_before: i64,
    /// Valid until (Unix seconds).
    pub not_after: i64,
    /// The kind of its key.
    pub key_type: Option<&'a str>,
    /// The names it covers.
    pub names: &'a [String],
}

/// Keeps what a node reported for its services; a service it did not report keeps what it had.
///
/// # Errors
/// Database errors.
pub async fn record_reported(
    conn: &mut PgConnection,
    node_id: Uuid,
    items: &[Reported<'_>],
) -> Result<(), sqlx::Error> {
    for item in items {
        if !["panel", "mail", "ftp"].contains(&item.service)
            || !["automatic", "custom", "self_signed"].contains(&item.source)
        {
            continue;
        }
        let cut = |t: &str, n: usize| t.chars().take(n).collect::<String>();
        let (issuer, not_before, not_after, key_type, names) = match &item.certificate {
            Some(c) => (
                Some(cut(c.issuer, 256)),
                Some(c.not_before),
                Some(c.not_after),
                c.key_type
                    .filter(|k| {
                        (1..=16).contains(&k.len())
                            && k.bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                    })
                    .map(str::to_owned),
                c.names.iter().take(100).cloned().collect::<Vec<_>>(),
            ),
            None => (None, None, None, None, Vec::new()),
        };
        sqlx::query(
            "INSERT INTO service_certificates
                 (node_id, service, reported_source, reported_host, issuer, not_before, not_after,
                  key_type, names, reported_error, reported_at)
             VALUES ($1, $2, $3, $4, $5, to_timestamp($6::bigint), to_timestamp($7::bigint), $8, $9, $10, now())
             ON CONFLICT (node_id, service) DO UPDATE SET
                 reported_source = EXCLUDED.reported_source, reported_host = EXCLUDED.reported_host,
                 issuer = EXCLUDED.issuer, not_before = EXCLUDED.not_before,
                 not_after = EXCLUDED.not_after, key_type = EXCLUDED.key_type,
                 names = EXCLUDED.names, reported_error = EXCLUDED.reported_error,
                 reported_at = now()",
        )
        .bind(node_id)
        .bind(item.service)
        .bind(item.source)
        .bind(item.host.map(|h| cut(h, 253)))
        .bind(issuer)
        .bind(not_before)
        .bind(not_after)
        .bind(key_type)
        .bind(names)
        .bind(item.error.map(|e| cut(e, 500)))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// The sealed key of an uploaded service certificate, found by its chain (the operation that
/// carries it names the service, not the node), with the node it was sealed for.
///
/// # Errors
/// Database errors.
pub async fn sealed_key_of(
    pool: &PgPool,
    service: &str,
    chain_pem: &str,
) -> Result<Option<(Uuid, Vec<u8>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT node_id, private_key_enc FROM service_certificates
         WHERE service = $1 AND chain_pem = $2 AND source = 'custom'
           AND private_key_enc IS NOT NULL
         ORDER BY changed_at DESC LIMIT 1",
    )
    .bind(service)
    .bind(chain_pem)
    .fetch_optional(pool)
    .await
}

/// What an uploaded service certificate's key is sealed to: that node's service and nothing
/// else.
#[must_use]
pub fn key_context(node_id: Uuid, service: &str) -> Vec<u8> {
    format!("service-certificate-key:{node_id}:{service}").into_bytes()
}
