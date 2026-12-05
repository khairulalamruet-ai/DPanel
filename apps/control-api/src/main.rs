//! Built Panel control plane HTTP API (Axum).
//!
//! Startup: load and validate configuration (`builtpanel-config`), initialise
//! telemetry, serve HTTP, shut down gracefully on SIGINT/SIGTERM.

mod app;
#[cfg(test)]
mod import_tests;
mod modules;
mod openapi;
mod secrets;
#[cfg(test)]
mod security_tests;
mod system_backup;

use std::{process::ExitCode, sync::Arc};

use builtpanel_config::ControlConfig;
use builtpanel_http_kit::health::Readiness;
use builtpanel_observability::{LogFormat, TelemetryConfig};

const SERVICE: &str = "control-api";

/// `EX_CONFIG` from sysexits.h: systemd and operators can tell config errors apart.
const EXIT_CONFIG: u8 = 78;

fn telemetry_config(config: &ControlConfig) -> TelemetryConfig {
    let mut t = TelemetryConfig::new(SERVICE);
    t.log_format = match config.log.format {
        builtpanel_config::LogFormat::Json => LogFormat::Json,
        builtpanel_config::LogFormat::Pretty => LogFormat::Pretty,
    };
    t.log_filter.clone_from(&config.log.filter);
    t.otlp_endpoint.clone_from(&config.log.otlp_endpoint);
    t
}

#[tokio::main]
async fn main() -> ExitCode {
    // Config comes first; telemetry is not up yet, so errors go to stderr.
    let config = match ControlConfig::load() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("{SERVICE}: {err}");
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    let telemetry = match builtpanel_observability::init(&telemetry_config(&config)) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("{SERVICE}: failed to initialise telemetry: {err}");
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    // Module manifests are part of the build; a broken one is a build mistake
    // that must not reach users half-working.
    let registry = match modules::registry() {
        Ok(registry) => {
            tracing::info!(
                modules = %registry.names().collect::<Vec<_>>().join(", "),
                "module registry built"
            );
            registry
        }
        Err(messages) => {
            for message in messages {
                tracing::error!("{message}");
                eprintln!("{SERVICE}: {message}");
            }
            telemetry.shutdown();
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    // Lazy pool: the API starts even if PostgreSQL is down; /ready reports it.
    let db = match config
        .database_url()
        .map_err(|e| e.to_string())
        .and_then(|url| {
            builtpanel_database::connect_lazy(
                &url,
                &builtpanel_database::PoolSettings {
                    max_connections: config.database.max_connections,
                    application_name: SERVICE.to_owned(),
                },
            )
            .map_err(|e| e.to_string())
        }) {
        Ok(pool) => pool,
        Err(err) => {
            tracing::error!(error = %err, "database configuration invalid");
            telemetry.shutdown();
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    // Redis: URL parsed now, connection opened on first use; /ready reports outages.
    let redis = match config
        .redis_url()
        .map_err(|e| e.to_string())
        .and_then(|url| builtpanel_cache::RedisHandle::new(&url).map_err(|e| e.to_string()))
    {
        Ok(handle) => handle,
        Err(err) => {
            tracing::error!(error = %err, "redis configuration invalid");
            telemetry.shutdown();
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    // Tell the database which modules this build has (retried until it works).
    tokio::spawn(modules::sync_until_done(db.clone(), registry.clone()));

    let readiness = Readiness::default()
        .with_probe("database", {
            let db = db.clone();
            Arc::new(move || {
                let db = db.clone();
                Box::pin(async move {
                    builtpanel_database::ping(&db)
                        .await
                        .map_err(|e| e.to_string())
                })
            })
        })
        .with_probe("redis", {
            let redis = redis.clone();
            Arc::new(move || {
                let redis = redis.clone();
                Box::pin(async move { redis.ping().await.map_err(|e| e.to_string()) })
            })
        });

    let hasher = match builtpanel_auth_core::password::PasswordHasher::new(
        builtpanel_auth_core::password::Argon2Params {
            memory_kib: config.auth.argon2_memory_kib,
            iterations: config.auth.argon2_iterations,
            parallelism: config.auth.argon2_parallelism,
        },
    ) {
        Ok(h) => h,
        Err(err) => {
            tracing::error!(error = %err, "password hashing configuration invalid");
            telemetry.shutdown();
            return ExitCode::from(EXIT_CONFIG);
        }
    };
    let sessions = builtpanel_session::SessionStore::new(
        redis.clone(),
        db.clone(),
        builtpanel_session::SessionConfig {
            idle_timeout: std::time::Duration::from_secs(
                u64::from(config.auth.session_idle_minutes) * 60,
            ),
            absolute_timeout: std::time::Duration::from_secs(
                u64::from(config.auth.session_absolute_hours) * 3600,
            ),
            sudo_window: std::time::Duration::from_secs(u64::from(config.auth.sudo_minutes) * 60),
            ..builtpanel_session::SessionConfig::default()
        },
    );
    let master_key = match config
        .master_key()
        .map_err(|e| e.to_string())
        .and_then(|key| {
            builtpanel_auth_core::secretbox::MasterKey::from_base64(
                secrecy::ExposeSecret::expose_secret(&key),
            )
            .map_err(|e| format!("secrets.master_key: {e}"))
        }) {
        Ok(key) => key,
        Err(err) => {
            tracing::error!(error = %err, "master key unavailable");
            telemetry.shutdown();
            return ExitCode::from(EXIT_CONFIG);
        }
    };
    let operation_secrets = secrets::operation_secrets(db.clone(), master_key.clone());
    let runner_key = master_key.clone();
    let system_key = master_key.clone();
    let notify_key = master_key.clone();
    let cluster_key = master_key.clone();
    let notify_sessions = sessions.clone();
    let minutes = |m: u32| std::time::Duration::from_secs(u64::from(m) * 60);
    let lockout = |threshold, lock_minutes| builtpanel_cache::lockout::LockoutPolicy {
        threshold,
        window: minutes(config.auth.lockout_window_minutes),
        lockout: minutes(lock_minutes),
    };
    // No CA yet is fine (enrollment then answers 503); a CA that exists but is
    // unusable (expired, wrong key, key readable by others) must not be ignored.
    let ca = match builtpanel_pki::load_ca_dir(&config.pki.ca_dir, time::OffsetDateTime::now_utc())
    {
        Ok(ca) => {
            tracing::info!(fingerprint = ca.fingerprint_sha256(), "node CA loaded");
            Some(Arc::new(ca))
        }
        Err(builtpanel_pki::PkiError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            tracing::warn!(
                dir = %config.pki.ca_dir.display(),
                "no node CA found: node enrollment is switched off; create one with `bpctl ca init`"
            );
            None
        }
        Err(err) => {
            tracing::error!(error = %err, "node CA unusable");
            telemetry.shutdown();
            return ExitCode::from(EXIT_CONFIG);
        }
    };
    // The agent port: mutual TLS, only with a CA and a server certificate.
    let gateway = match (config.agent.stream_listen, &ca) {
        (None, _) => None,
        (Some(_), None) => {
            tracing::error!(
                "agent.stream_listen is set but there is no node CA: run `bpctl ca init`"
            );
            telemetry.shutdown();
            return ExitCode::from(EXIT_CONFIG);
        }
        (Some(addr), Some(ca)) => {
            let tls = match builtpanel_node_gateway::tls::load_server_config(
                ca.certificate_pem(),
                &config.pki.ca_dir,
            ) {
                Ok(tls) => tls,
                Err(err) => {
                    tracing::error!(error = %err, "agent port TLS unusable: create the server certificate with `bpctl ca issue-server`");
                    telemetry.shutdown();
                    return ExitCode::from(EXIT_CONFIG);
                }
            };
            let listener = match builtpanel_node_gateway::bind(addr).await {
                Ok(l) => l,
                Err(err) => {
                    tracing::error!(%addr, error = %err, "failed to bind the agent port");
                    return ExitCode::FAILURE;
                }
            };
            tracing::info!(%addr, "agent port listening (mutual TLS)");
            Some((
                builtpanel_node_gateway::Gateway::new(
                    db.clone(),
                    tls,
                    builtpanel_node_gateway::Settings::default(),
                ),
                listener,
            ))
        }
    };
    let operations = builtpanel_operations::Operations::new(db.clone());
    let nodes = builtpanel_mod_nodes::NodesState {
        db: db.clone(),
        sessions: sessions.clone(),
        public_url: config.agent.public_url.as_deref().map(Into::into),
        stream_url: config.agent.stream_url.as_deref().map(Into::into),
        token_ttl: std::time::Duration::from_secs(
            u64::from(config.agent.enrollment_token_minutes) * 60,
        ),
        ca,
        limiter: builtpanel_mod_nodes::enrollment_limiter(redis.clone()),
        gateway: gateway.as_ref().map(|(gateway, _)| gateway.clone()),
        operations: operations.clone(),
        audit: builtpanel_audit::AuditWriter::new(db.clone()),
        migrate: Default::default(),
    };
    let admin = builtpanel_mod_admin::AdminState {
        db: db.clone(),
        sessions: sessions.clone(),
        hasher: hasher.clone(),
    };
    let auth = builtpanel_mod_auth::AuthState {
        db: db.clone(),
        sessions,
        hasher,
        limits: builtpanel_mod_auth::LoginLimits::new(
            redis.clone(),
            lockout(config.auth.lockout_threshold, config.auth.lockout_minutes),
            lockout(
                config.auth.ip_lockout_threshold,
                config.auth.ip_lockout_minutes,
            ),
        ),
        trusted_proxies: config.trusted_proxies.clone().into(),
        redis: redis.clone(),
        master_key,
        totp_issuer: config.auth.totp_issuer.trim().into(),
        root_login: config
            .auth
            .root_login_socket
            .clone()
            .map(builtpanel_mod_auth::root_login::RootLogin::new),
        audit: builtpanel_audit::AuditWriter::new(db.clone()),
    };

    let handle = telemetry.prometheus_handle();
    let trusted_proxies: Arc<[std::net::IpAddr]> = config.trusted_proxies.clone().into();
    let base = app::base_router(app::AppState {
        metrics: Arc::new(move || handle.render()),
        readiness,
        trusted_proxies: trusted_proxies.clone(),
        fleet: match config.metrics_token() {
            Ok(Some(token)) => Some(app::FleetMetrics {
                db: db.clone(),
                token: Arc::new(token),
            }),
            Ok(None) => None,
            Err(error) => {
                tracing::error!(%error, "the metrics token cannot be used");
                return ExitCode::from(EXIT_CONFIG);
            }
        },
    });
    // Module routes: core modules at once, the others as soon as the modules
    // table can be read, and again whenever an administrator switches one.
    // The license: without an authority in the configuration nothing is checked.
    let license =
        match builtpanel_mod_license::service::LicenseService::new(db.clone(), &config.license) {
            Ok(l) => Arc::new(l),
            Err(message) => {
                tracing::error!(%message, "the license settings cannot be used");
                telemetry.shutdown();
                return ExitCode::from(EXIT_CONFIG);
            }
        };
    if license.enabled() {
        tracing::info!(installation = ?license.installation_id(), "licensing is on");
    }
    // The DNS server zones are pushed to, when there is one: the sync below and the
    // administrators' cleanup (T21.03) use it.
    let dns_provider: Option<Arc<dyn builtpanel_dns::DnsProvider>> =
        match config.dns.powerdns_url.clone() {
            None => None,
            Some(url) => match config.powerdns_api_key() {
                Ok(api_key) => Some(Arc::new(builtpanel_dns::powerdns::PowerDns::new(
                    &builtpanel_dns::powerdns::Config {
                        url,
                        api_key,
                        server_id: config.dns.powerdns_server_id.clone(),
                    },
                ))),
                Err(err) => {
                    tracing::error!(error = %err, "DNS API key unavailable");
                    telemetry.shutdown();
                    return ExitCode::from(EXIT_CONFIG);
                }
            },
        };
    let (mount, settings) = match modules::mount(
        modules::States {
            auth,
            admin,
            nodes,
            spool_dir: config.imports.spool_dir.clone(),
            license: license.clone(),
            dns: dns_provider.clone(),
        },
        base,
    ) {
        Ok(mounted) => mounted,
        Err(messages) => {
            for message in messages {
                tracing::error!("{message}");
            }
            telemetry.shutdown();
            return ExitCode::from(EXIT_CONFIG);
        }
    };
    tracing::info!(
        modules = %settings.modules().map(|m| m.module.as_str()).collect::<Vec<_>>().join(", "),
        "settings schemas valid"
    );
    // What the notification channels are to get is sent every half minute, and the inboxes of what is old
    // are cleared once a day. Like every job below, an administrator can change how often it runs
    // (Server, Scheduled actions).
    {
        use builtpanel_mod_system::jobs::{Spec, spawn};
        use std::time::Duration;
        let state = Arc::new(builtpanel_mod_notifications::NotificationsState {
            db: db.clone(),
            sessions: notify_sessions,
            settings: Arc::new(std::sync::OnceLock::from(settings.clone())),
            master_key: notify_key,
        });
        spawn(
            db.clone(),
            Spec {
                key: "notifications_delivery",
                title: "Send notifications",
                description: "Sends what the notification channels (mail and others) are waiting for.",
                default_interval: Duration::from_secs(30),
                min_interval: Duration::from_secs(10),
            },
            {
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move {
                        builtpanel_mod_notifications::deliver_due(&state).await;
                        Ok(())
                    }
                }
            },
        );
        spawn(
            db.clone(),
            Spec {
                key: "notifications_cleanup",
                title: "Clear old notifications",
                description: "Removes the notifications that are older than 90 days.",
                default_interval: Duration::from_secs(24 * 3600),
                min_interval: Duration::from_secs(3600),
            },
            move || {
                let state = state.clone();
                async move {
                    builtpanel_database::notifications::prune(&state.db, 90)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
            },
        );
    }
    // Imports that were running when the panel last stopped cannot go on by themselves.
    if let Err(error) = builtpanel_mod_migration::exec::end_interrupted(&db).await {
        tracing::warn!(%error, "could not end the imports that were interrupted");
    }
    {
        use builtpanel_mod_system::jobs::{Spec, spawn};
        use std::time::Duration;
        let spool_dir = config.imports.spool_dir.clone();
        spawn(
            db.clone(),
            Spec {
                key: "spool_sweep",
                title: "Clean up uploads",
                description: "Removes uploaded dumps nobody needs any more and cancels forgotten uploads and file transfers.",
                default_interval: Duration::from_secs(120),
                min_interval: Duration::from_secs(30),
            },
            {
                let db = db.clone();
                move || {
                    let (db, spool_dir) = (db.clone(), spool_dir.clone());
                    async move {
                        let mut failed = Vec::new();
                        if let Err(error) =
                            builtpanel_mod_databases::imports::sweep(&db, &spool_dir).await
                        {
                            failed.push(format!("import spool: {error}"));
                        }
                        if let Err(error) =
                            builtpanel_mod_files::transfers::sweep(&db, &spool_dir).await
                        {
                            failed.push(format!("file transfers: {error}"));
                        }
                        if failed.is_empty() {
                            Ok(())
                        } else {
                            Err(failed.join("; "))
                        }
                    }
                }
            },
        );
    }
    {
        use builtpanel_mod_system::jobs::{Spec, spawn};
        use std::time::Duration;
        let system = Arc::new(system_backup::Executor::new(
            db.clone(),
            system_key,
            std::sync::Arc::new(config.clone()),
            config.imports.spool_dir.join("system-backup"),
        ));
        let runner_key = Arc::new(runner_key);
        spawn(
            db.clone(),
            Spec {
                key: "backup_runner",
                title: "Backups",
                description: "Makes the backups that are due, removes the old ones, moves accounts between nodes and makes the panel's own backup.",
                default_interval: Duration::from_secs(30),
                min_interval: Duration::from_secs(10),
            },
            {
                let db = db.clone();
                move || {
                    let (db, system, runner_key) = (db.clone(), system.clone(), runner_key.clone());
                    async move {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
                        let mut failed = Vec::new();
                        if let Err(error) =
                            builtpanel_mod_backups::runner::tick(&db, &runner_key, now).await
                        {
                            failed.push(format!("backup runner: {error}"));
                        }
                        if let Err(error) =
                            builtpanel_mod_backups::transfer::tick(&db, &runner_key).await
                        {
                            failed.push(format!("node transfers: {error}"));
                        }
                        system.run().await;
                        if failed.is_empty() {
                            Ok(())
                        } else {
                            Err(failed.join("; "))
                        }
                    }
                }
            },
        );
    }
    // Usage readings are rolled up into hours, and old ones removed (T10.09).
    builtpanel_mod_system::jobs::spawn(
        db.clone(),
        builtpanel_mod_system::jobs::Spec {
            key: "usage_rollup",
            title: "Roll up usage",
            description: "Rolls the usage readings up into hours and removes the old ones.",
            default_interval: std::time::Duration::from_secs(900),
            min_interval: std::time::Duration::from_secs(60),
        },
        {
            let db = db.clone();
            move || {
                let db = db.clone();
                async move {
                    builtpanel_database::usage::maintain(&db)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
            }
        },
    );
    // Server utilities, Bandwidth: tells the administrators once a month when a node's traffic
    // reaches the alert level set for it.
    builtpanel_mod_system::jobs::spawn(
        db.clone(),
        builtpanel_mod_system::jobs::Spec {
            key: "bandwidth_alerts",
            title: "Bandwidth alerts",
            description: "Tells the administrators when a node's traffic this month reaches its alert level.",
            default_interval: std::time::Duration::from_secs(3600),
            min_interval: std::time::Duration::from_secs(300),
        },
        {
            let db = db.clone();
            move || {
                let db = db.clone();
                async move {
                    builtpanel_mod_usage::check_bandwidth_alerts(&db)
                        .await
                        .map(|_| ())
                }
            }
        },
    );
    // The panel's own update: looks for a new release now and then, tells the administrators about
    // it, and installs it by itself when the settings (system module) say so.
    tokio::spawn(builtpanel_mod_system::update::run_auto(
        db.clone(),
        settings.clone(),
        std::sync::Arc::new(builtpanel_mod_system::update::UpdateConfig::from_env()),
    ));
    // What has been in the accounts' trash longer than the setting says goes for good.
    builtpanel_mod_system::jobs::spawn(
        db.clone(),
        builtpanel_mod_system::jobs::Spec {
            key: "trash_and_disk_usage",
            title: "Empty trash and measure disk use",
            description: "Removes what has been in the accounts' trash for too long and measures how much disk each account uses.",
            default_interval: std::time::Duration::from_secs(3600),
            min_interval: std::time::Duration::from_secs(300),
        },
        {
            let (db, settings) = (db.clone(), settings.clone());
            move || {
                let (db, settings) = (db.clone(), settings.clone());
                async move {
                    let mut failed = Vec::new();
                    if let Err(error) = builtpanel_mod_files::purge_trash(&db, &settings).await {
                        failed.push(format!("trash: {error}"));
                    }
                    if let Err(error) = builtpanel_mod_files::measure_usage(&db).await {
                        failed.push(format!("disk usage: {error}"));
                    }
                    if failed.is_empty() {
                        Ok(())
                    } else {
                        Err(failed.join("; "))
                    }
                }
            }
        },
    );
    // Mail: what the mail servers have to be told, the DNS records mail needs, and the hold of a
    // domain that sends too much (T13).
    builtpanel_mod_system::jobs::spawn(
        db.clone(),
        builtpanel_mod_system::jobs::Spec {
            key: "mail_tick",
            title: "Mail servers",
            description: "Tells the mail servers what changed, keeps the DNS records mail needs and holds a domain that sends too much.",
            default_interval: std::time::Duration::from_secs(15),
            min_interval: std::time::Duration::from_secs(5),
        },
        {
            let (db, settings) = (db.clone(), settings.clone());
            move || {
                let (db, settings) = (db.clone(), settings.clone());
                async move {
                    builtpanel_mod_mail::tick::tick(&db, &settings)
                        .await
                        .map_err(|e| e.to_string())
                }
            }
        },
    );
    tokio::spawn(modules::follow_enabled(
        db.clone(),
        mount.clone(),
        std::time::Duration::from_secs(15),
    ));
    // While the license is not good, changes are closed (reading and the license page stay).
    // API keys (T18.11): the tools are the operations of the API description; the gate lets a
    // request that brings a key in, as the key's owner, when the key covers it.
    builtpanel_api_keys::set_catalog(builtpanel_api_keys::Catalog::from_openapi(
        &serde_json::to_value(openapi::document()).unwrap_or_default(),
    ));
    let app = app::router(app::guarded(mount.service(), db.clone()), trusted_proxies);
    // The MCP endpoint runs each tool call through the whole application.
    builtpanel_api_keys::set_router(app.clone());
    // The event relay: hands outbox events to the enabled modules.
    let relay = builtpanel_events::Relay::new(
        db.clone(),
        {
            let mount = mount.clone();
            Arc::new(move || mount.active_modules())
        },
        builtpanel_events::Settings::default(),
    );

    // One signal stops the API and the agent port.
    let (stop, stopped) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = stop.send(true);
    });
    // The dispatcher lives next to the agent port: it needs the live sessions.
    let dispatcher_task = gateway.as_ref().and_then(|(gateway, _)| {
        let results = gateway.take_results()?;
        let dispatcher = builtpanel_dispatcher::Dispatcher::new(
            operations.clone(),
            gateway.clone(),
            Some(redis.clone()),
            builtpanel_dispatcher::Settings::default(),
        )
        .with_secrets(operation_secrets);
        Some(tokio::spawn(dispatcher.run(results, stopped.clone())))
    });
    let relay_task = tokio::spawn(relay.run(stopped.clone()));
    let license_task = tokio::spawn(license.clone().run(stopped.clone()));
    // Zones kept in the panel are pushed to the DNS server, when there is one.
    let dns_task = match dns_provider {
        None => {
            tracing::info!("DNS sync is off: dns.powerdns_url is not set");
            None
        }
        Some(provider) => {
            let sync = builtpanel_dns::sync::ZoneSync::new(
                db.clone(),
                provider,
                Arc::new(SettingsNameservers {
                    registry: settings.clone(),
                    db: db.clone(),
                }),
            );
            Some(tokio::spawn(sync.run(
                std::time::Duration::from_secs(u64::from(config.dns.sync_seconds)),
                stopped.clone(),
            )))
        }
    };
    // The DNS cluster (T21.06): every zone to each enabled server as well, while it is on.
    let cluster_task = {
        let cluster = builtpanel_dns::cluster::ClusterSync::new(
            db.clone(),
            cluster_key,
            Arc::new(builtpanel_dns::cluster::PowerDnsFactory),
            Arc::new(SettingsNameservers {
                registry: settings.clone(),
                db: db.clone(),
            }),
        );
        tokio::spawn(cluster.run(
            std::time::Duration::from_secs(u64::from(config.dns.sync_seconds)),
            std::time::Duration::from_secs(60),
            stopped.clone(),
        ))
    };
    let gateway_task =
        gateway.map(|(gateway, listener)| tokio::spawn(gateway.serve(listener, stopped.clone())));

    let addr = config.listen;
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(%addr, error = %err, "failed to bind");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(%addr, version = builtpanel_common::VERSION, "{SERVICE} listening");
    // Connect info gives handlers the peer address (login events, sessions).
    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let mut stopped = stopped.clone();
        async move {
            let _ = stopped.wait_for(|stop| *stop).await;
        }
    })
    .await;
    if let Some(task) = gateway_task {
        let _ = task.await;
    }
    if let Some(task) = dispatcher_task {
        let _ = task.await;
    }
    let _ = relay_task.await;
    let _ = license_task.await;
    if let Some(task) = dns_task {
        let _ = task.await;
    }
    let _ = cluster_task.await;

    db.close().await;
    telemetry.shutdown();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{SERVICE}: server error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received");
}

/// The name servers the administrator set in the domains module's settings.
struct SettingsNameservers {
    registry: Arc<builtpanel_settings::SettingsRegistry>,
    db: builtpanel_database::sqlx::PgPool,
}

impl builtpanel_dns::sync::NameserverSource for SettingsNameservers {
    fn nameservers(&self) -> builtpanel_dns::BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            // A settings read that fails leaves the zones as they are: no name
            // servers means "do not change the ones the server has".
            builtpanel_mod_domains::nameservers::configured(&self.registry, &self.db)
                .await
                .unwrap_or_default()
        })
    }
}
