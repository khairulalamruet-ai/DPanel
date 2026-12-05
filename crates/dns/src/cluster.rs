//! The DNS cluster (T21.06): the panel pushes every zone to each enabled server of the cluster
//! through its PowerDNS API, besides the DNS server of the settings. There is no AXFR or NOTIFY:
//! every server is written the same way, so the role of a server is only shown.
//!
//! Each server has its own state for each zone (`dns_server_zones`): the zone's revision it has
//! (the revision goes up with every change of the zone's records or DNSSEC keys) and the name
//! servers it was pushed with. A pass pushes what a server does not have the latest of, so a
//! server that is down holds up no other, and one that comes back (or is turned on again) gets
//! what it missed. DNSSEC keys go to every server as the same keys: the panel keeps each private
//! key sealed and puts it on a server that does not have it.
//!
//! Failures in a row (a server that cannot be reached, by a push or a health check) are counted;
//! at the server's limit (10 unless set otherwise, or never) it is turned off and the
//! administrators are told (`dns_server_down`). They are told as well when a server that was
//! healthy stops answering. A zone a server refuses is marked there and tried again after a
//! while; it does not count against the server.
//!
//! With the cluster off nothing here runs, and zones go only to the DNS server of the settings.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use builtpanel_auth_core::secretbox::MasterKey;
use builtpanel_database::{dns as zones, dns_keys, dns_servers as store, sqlx::PgPool};
use secrecy::SecretString;
use tokio::sync::watch;
use uuid::Uuid;

use crate::{
    DnsError, DnsProvider, ZoneSpec,
    dnssec::{Algorithm, KeyType, NewKey},
    powerdns,
    sync::NameserverSource,
};

/// How many zones one pass pushes to a server.
const BATCH: i64 = 100;
/// How long a health check may take.
pub const CHECK_WAIT: Duration = Duration::from_secs(10);

/// Makes a client for a server of the cluster.
pub trait ProviderFactory: Send + Sync + 'static {
    /// A client for the server at `api_url` with PowerDNS server id `server_id`.
    fn provider(
        &self,
        api_url: &str,
        server_id: &str,
        api_key: SecretString,
    ) -> Arc<dyn DnsProvider>;
}

/// PowerDNS servers.
#[derive(Debug, Default, Clone, Copy)]
pub struct PowerDnsFactory;

impl ProviderFactory for PowerDnsFactory {
    fn provider(
        &self,
        api_url: &str,
        server_id: &str,
        api_key: SecretString,
    ) -> Arc<dyn DnsProvider> {
        Arc::new(powerdns::PowerDns::new(&powerdns::Config {
            url: api_url.to_owned(),
            api_key,
            server_id: server_id.to_owned(),
        }))
    }
}

/// Opens a server's sealed API key.
#[must_use]
pub fn open_key(master_key: &MasterKey, server_id: Uuid, sealed: &[u8]) -> Option<SecretString> {
    master_key
        .open(&store::key_context(server_id), sealed)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(SecretString::from)
}

/// Asks a server for its version within [`CHECK_WAIT`]: the version and how long it took.
///
/// # Errors
/// The server's error, or [`DnsError::Unavailable`] when it did not answer in time.
pub async fn probe(provider: &dyn DnsProvider) -> Result<(String, i32), DnsError> {
    let started = Instant::now();
    match tokio::time::timeout(CHECK_WAIT, provider.version()).await {
        Ok(Ok(version)) => Ok((
            version,
            i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX),
        )),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(DnsError::Unavailable(format!(
            "no answer within {} seconds",
            CHECK_WAIT.as_secs()
        ))),
    }
}

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClusterStats {
    /// Zones pushed to a server.
    pub pushed: usize,
    /// Pushes that failed.
    pub failed: usize,
    /// Zones removed from a server.
    pub removed: usize,
}

/// Why a push failed.
#[derive(Debug, thiserror::Error)]
enum PushError {
    #[error(transparent)]
    Dns(#[from] DnsError),
    #[error(transparent)]
    Database(#[from] builtpanel_database::sqlx::Error),
}

/// Pushes the panel's zones to the servers of the cluster.
#[derive(Clone)]
pub struct ClusterSync {
    db: PgPool,
    master_key: MasterKey,
    factory: Arc<dyn ProviderFactory>,
    nameservers: Arc<dyn NameserverSource>,
    retry_errors_after: Duration,
}

impl ClusterSync {
    /// A cluster sync of `db`; servers' keys are opened with `master_key`, clients made by
    /// `factory`, and zones get `nameservers` as their apex name servers.
    #[must_use]
    pub fn new(
        db: PgPool,
        master_key: MasterKey,
        factory: Arc<dyn ProviderFactory>,
        nameservers: Arc<dyn NameserverSource>,
    ) -> Self {
        Self {
            db,
            master_key,
            factory,
            nameservers,
            retry_errors_after: Duration::from_secs(15 * 60),
        }
    }

    fn provider_for(&self, server: &store::Server, sealed: &[u8]) -> Option<Arc<dyn DnsProvider>> {
        let key = open_key(&self.master_key, server.id, sealed);
        if key.is_none() {
            tracing::warn!(server = %server.name, "the DNS server's API key cannot be opened");
        }
        key.map(|key| {
            self.factory
                .provider(&server.api_url, &server.server_id, key)
        })
    }

    /// One pass: every enabled server gets the zones it does not have the latest of, and loses
    /// the zones deleted in the panel.
    pub async fn run_once(&self) -> ClusterStats {
        let mut stats = ClusterStats::default();
        match store::cluster_enabled(&self.db).await {
            Ok(true) => {}
            Ok(false) => return stats,
            Err(error) => {
                tracing::warn!(%error, "could not read whether the DNS cluster is on");
                return stats;
            }
        }
        let servers = match store::enabled_with_keys(&self.db).await {
            Ok(servers) => servers,
            Err(error) => {
                tracing::warn!(%error, "could not list the DNS servers");
                return stats;
            }
        };
        let nameservers = self.nameservers.nameservers().await;
        let digest = nameservers.join(",");
        for (server, sealed) in servers {
            if let Some(provider) = self.provider_for(&server, &sealed) {
                self.sync_server(
                    &server,
                    provider.as_ref(),
                    &nameservers,
                    &digest,
                    &mut stats,
                )
                .await;
            }
        }
        stats
    }

    /// Pushes what one server lacks, whether or not the cluster is on (an administrator's
    /// resync). Returns how many zones were pushed and how many failed.
    pub async fn sync_one(&self, server_id: Uuid) -> ClusterStats {
        let mut stats = ClusterStats::default();
        let Ok(Some(server)) = store::get(&self.db, server_id).await else {
            return stats;
        };
        let Ok(Some(sealed)) = store::sealed_key(&self.db, server_id).await else {
            return stats;
        };
        if let Some(provider) = self.provider_for(&server, &sealed) {
            let nameservers = self.nameservers.nameservers().await;
            let digest = nameservers.join(",");
            self.sync_server(
                &server,
                provider.as_ref(),
                &nameservers,
                &digest,
                &mut stats,
            )
            .await;
        }
        stats
    }

    async fn sync_server(
        &self,
        server: &store::Server,
        provider: &dyn DnsProvider,
        nameservers: &[String],
        digest: &str,
        stats: &mut ClusterStats,
    ) {
        let retry = i32::try_from(self.retry_errors_after.as_secs()).unwrap_or(i32::MAX);
        let behind = match store::zones_behind(&self.db, server.id, digest, retry, BATCH).await {
            Ok(zones) => zones,
            Err(error) => {
                tracing::warn!(%error, "could not list the zones to push");
                return;
            }
        };
        let mut pushed = Vec::new();
        let mut down = false;
        for zone in behind {
            match self.push(provider, &zone, nameservers).await {
                Ok(()) => {
                    stats.pushed += 1;
                    pushed.push((zone.id, zone.name.clone()));
                    if let Err(error) =
                        store::zone_pushed(&self.db, server.id, zone.id, zone.revision, digest)
                            .await
                    {
                        tracing::warn!(%error, "could not record a pushed zone");
                    }
                }
                Err(PushError::Dns(error)) => {
                    stats.failed += 1;
                    tracing::warn!(server = %server.name, zone = %zone.name, %error, "zone not pushed to the DNS server");
                    let text = error.to_string();
                    let _ = store::zone_failed(
                        &self.db,
                        server.id,
                        zone.id,
                        zone.revision,
                        !error.is_retryable(),
                        &text,
                    )
                    .await;
                    // Not reachable: the server is down for every zone; wait for the next pass.
                    if error.is_retryable() {
                        self.count_failure(server, &text).await;
                        down = true;
                        break;
                    }
                }
                Err(PushError::Database(error)) => {
                    tracing::warn!(%error, "could not read a zone to push");
                    down = true;
                    break;
                }
            }
        }
        self.record_serials(server, provider, &pushed).await;
        if down {
            return;
        }
        let names = match store::removals(&self.db, server.id, BATCH).await {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(%error, "could not list the zones to remove");
                return;
            }
        };
        for name in names {
            match zones::zone_name_exists(&self.db, &name).await {
                Ok(true) => {
                    let _ = store::finish_removal(&self.db, server.id, &name).await;
                    continue;
                }
                Ok(false) => {}
                Err(_) => return,
            }
            match provider.delete_zone(&name).await {
                Ok(()) => {
                    stats.removed += 1;
                    let _ = store::finish_removal(&self.db, server.id, &name).await;
                }
                Err(error) => {
                    tracing::warn!(server = %server.name, zone = %name, %error, "zone not removed from the DNS server");
                    if error.is_retryable() {
                        self.count_failure(server, &error.to_string()).await;
                    }
                    return;
                }
            }
        }
    }

    /// Keeps the serial the server reports now for each zone just pushed, so a later change made
    /// on the server itself shows (T21.07).
    async fn record_serials(
        &self,
        server: &store::Server,
        provider: &dyn DnsProvider,
        pushed: &[(Uuid, String)],
    ) {
        if pushed.is_empty() {
            return;
        }
        let serials = match provider.zone_serials().await {
            Ok(serials) => serials,
            Err(error) => {
                tracing::warn!(server = %server.name, %error, "could not read the serials just pushed");
                return;
            }
        };
        for (id, name) in pushed {
            if let Ok(i) = serials.binary_search_by(|(n, _)| n.as_str().cmp(name)) {
                let _ =
                    store::record_serial(&self.db, server.id, *id, i64::from(serials[i].1)).await;
            }
        }
    }

    async fn push(
        &self,
        provider: &dyn DnsProvider,
        zone: &store::ClusterZone,
        nameservers: &[String],
    ) -> Result<(), PushError> {
        let records: Vec<_> = zones::records(&self.db, zone.id)
            .await?
            .into_iter()
            .map(|r| r.record)
            .collect();
        provider
            .ensure_zone(&ZoneSpec {
                name: zone.name.clone(),
                nameservers: nameservers.to_vec(),
            })
            .await?;
        provider.replace_records(&zone.name, &records).await?;
        self.push_keys(provider, zone).await
    }

    /// Makes the server's DNSSEC keys of a zone the panel's: the same keys, on or off alike.
    async fn push_keys(
        &self,
        provider: &dyn DnsProvider,
        zone: &store::ClusterZone,
    ) -> Result<(), PushError> {
        let ours = dns_keys::of_zone(&self.db, zone.id).await?;
        let theirs = provider.list_keys(&zone.name).await?;
        for key in &theirs {
            if !ours.iter().any(|o| o.dnskey == key.dnskey) {
                provider.delete_key(&zone.name, key.id).await?;
            }
        }
        for key in &ours {
            match theirs.iter().find(|t| t.dnskey == key.dnskey) {
                Some(t) if t.active != key.active => {
                    provider
                        .set_key_active(&zone.name, t.id, key.active)
                        .await?;
                }
                Some(_) => {}
                None => {
                    let refused = |what: &str| {
                        PushError::Dns(DnsError::Rejected(format!(
                            "the DNSSEC key {} of {}: {what}",
                            key.key_tag, zone.name
                        )))
                    };
                    let sealed = dns_keys::sealed_private(&self.db, key.id)
                        .await?
                        .ok_or_else(|| refused("gone"))?;
                    let private = self
                        .master_key
                        .open(&dns_keys::key_context(zone.id, &key.dnskey), &sealed)
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                        .ok_or_else(|| refused("its private key cannot be opened"))?;
                    let key_type =
                        KeyType::parse(&key.key_type).ok_or_else(|| refused("unknown type"))?;
                    let algorithm = Algorithm::parse(&key.algorithm)
                        .ok_or_else(|| refused("unknown algorithm"))?;
                    provider
                        .add_key(
                            &zone.name,
                            &NewKey {
                                key_type,
                                algorithm,
                                active: key.active,
                                private_key: Some(SecretString::from(private)),
                            },
                        )
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn count_failure(&self, server: &store::Server, error: &str) {
        match store::server_failed(&self.db, server.id, error).await {
            Ok(Some(failed)) if failed.disabled || failed.was_healthy => {
                if failed.disabled {
                    tracing::warn!(server = %server.name, "DNS server turned off after too many failures in a row");
                }
                if let Err(error) =
                    store::announce_down(&self.db, server.id, &server.name, error, failed.disabled)
                        .await
                {
                    tracing::warn!(%error, "could not tell the administrators a DNS server is down");
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "could not count a DNS server's failure"),
        }
    }

    /// Asks every enabled server for its version and records how it went. Off while the cluster
    /// is off.
    pub async fn check_health(&self) {
        if !store::cluster_enabled(&self.db).await.unwrap_or(false) {
            return;
        }
        let Ok(servers) = store::enabled_with_keys(&self.db).await else {
            return;
        };
        for (server, sealed) in servers {
            let Some(provider) = self.provider_for(&server, &sealed) else {
                continue;
            };
            match probe(provider.as_ref()).await {
                Ok((version, latency)) => {
                    if let Err(error) =
                        store::server_healthy(&self.db, server.id, &version, latency).await
                    {
                        tracing::warn!(%error, "could not record a DNS server's health");
                    }
                }
                Err(error) => self.count_failure(&server, &error.to_string()).await,
            }
        }
    }

    /// Runs a pass every `every` and a health check every `health_every` until `shutdown`
    /// turns `true`.
    pub async fn run(
        self,
        every: Duration,
        health_every: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut health = tokio::time::interval(health_every);
        health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = stopped(&mut shutdown) => return,
                _ = tick.tick() => {
                    let stats = self.run_once().await;
                    if stats != ClusterStats::default() {
                        tracing::info!(?stats, "DNS cluster pass");
                    }
                }
                _ = health.tick() => self.check_health().await,
            }
        }
    }
}

/// Resolves when shutdown is requested (the guard `wait_for` returns is dropped before this
/// future yields, so it can be sent between threads).
async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}
