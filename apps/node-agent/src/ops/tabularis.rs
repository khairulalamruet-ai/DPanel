//! The database studio of a tenant: Tabularis web (Apache-2.0), one container per tenant.
//!
//! `bp-<tenant>-studio` runs our studio image (role `studio`: the official Tabularis web image
//! with its database drivers) on the tenant's network, as the image's own user, with a read-only
//! root and no capabilities; what Tabularis keeps is in memory (every sign-in gives it the
//! connections again). It runs in
//! `managed-only` mode behind proxy authentication: it trusts only requests that carry the
//! tenant's proxy secret, which only the agent's sign-in gate ([`crate::studiogate`]) adds, and
//! the tenant can open the connections it was given but never change them.
//!
//! Opening the studio (`open_studio`):
//!
//! 1. makes sure the container runs (it is made again when the studio's host name changed),
//! 2. makes temporary database accounts with all rights on the tenant's databases (MariaDB and
//!    PostgreSQL, one each), dropped when the session's time is up,
//! 3. gives Tabularis the tenant's databases as connections through its provisioning API (from
//!    a one-off container on the tenant's network; the credentials go in its environment, never
//!    on a command line), and takes away the ones of databases that are gone,
//! 4. keeps the sign-in under the SHA-256 of the token the browser holds, for the gate.
//!
//! The per-tenant secrets (proxy secret, provisioning token, the key Tabularis encrypts its
//! secrets with) are made once and kept in the agent's state, readable by the agent only.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use builtpanel_docker_manager::{
    ContainerSpec, DockerError, Name, Network, PublishedPort, Restart, Tmpfs,
};
use builtpanel_domain::TenantUsername;
use builtpanel_node_protocol::{AgentError, ErrorCode, Operation, Output};
use builtpanel_tenant_stack::{Allowlist, Role, network_name};
use mysql_async::prelude::Queryable as _;
use serde::{Deserialize, Serialize};

use super::{
    db, pg,
    pma::now,
    sqlimport::{failed, invalid, random_password, server_words},
    tenant::{TenantContext, docker_error, pull_with_fallback},
};

const MIB: u64 = 1024 * 1024;
/// How long a sign-in link works after it was made.
pub const LINK_SECS: i64 = 300;
/// The port Tabularis listens on inside its container.
pub const PORT: u16 = 8080;

/// Where the studio keeps its state: `<state>/studio`.
#[must_use]
pub fn base(vhosts_root: &Path) -> PathBuf {
    vhosts_root.with_file_name("studio")
}

/// The tenants that have a studio: one file each, `<state>/studio/tenants/<tenant>.json`.
#[must_use]
pub fn tenants_dir(vhosts_root: &Path) -> PathBuf {
    base(vhosts_root).join("tenants")
}

/// The sign-ins nobody used yet: `<state>/studio/sessions/<sha256 of the token>`.
#[must_use]
pub fn sessions_dir(vhosts_root: &Path) -> PathBuf {
    base(vhosts_root).join("sessions")
}

fn accounts_dir(vhosts_root: &Path) -> PathBuf {
    base(vhosts_root).join("accounts")
}

/// The container of a tenant's studio.
///
/// # Errors
/// A name Docker would not take.
pub fn container_name(tenant: &TenantUsername) -> Result<Name, AgentError> {
    db::name(&format!("bp-{}-studio", tenant.as_str()))
}

/// What the agent keeps about one tenant's studio.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TenantStudio {
    /// Tabularis trusts a request that carries this (only the gate adds it).
    pub proxy_secret: String,
    /// The provisioning API's token.
    pub provisioning_token: String,
    /// The key Tabularis encrypts its stored secrets with.
    pub secret_key: String,
    /// The host name the container was made for (its public address).
    #[serde(default)]
    pub host: String,
    /// The connections it was given (their references), to take away those of databases that
    /// are gone.
    #[serde(default)]
    pub connections: BTreeSet<String>,
}

/// One sign-in, waiting for the browser.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Signin {
    /// The tenant.
    pub tenant: String,
    /// Who signs in (the tenant's name, or `admin:<name>`).
    pub user: String,
    /// Until when the link works (Unix seconds).
    pub link_expires: i64,
    /// Until when the session lasts (Unix seconds).
    pub session_ends: i64,
}

fn disk(what: &str, err: &std::io::Error) -> AgentError {
    failed(&format!("{what}: {}", err.kind())).retryable()
}

/// Writes a file only the agent reads, by a rename.
fn write_secret(path: &Path, text: &str) -> std::io::Result<()> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn random_hex(bytes: usize) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// What is kept about a tenant's studio, if it has one.
#[must_use]
pub fn load(vhosts_root: &Path, tenant: &str) -> Option<TenantStudio> {
    let text =
        std::fs::read_to_string(tenants_dir(vhosts_root).join(format!("{tenant}.json"))).ok()?;
    serde_json::from_str(&text).ok()
}

fn save(vhosts_root: &Path, tenant: &str, studio: &TenantStudio) -> Result<(), AgentError> {
    let dir = tenants_dir(vhosts_root);
    std::fs::create_dir_all(&dir).map_err(|e| disk("cannot keep the studio", &e))?;
    let text = serde_json::to_string(studio).map_err(|_| failed("cannot keep the studio"))?;
    write_secret(&dir.join(format!("{tenant}.json")), &text)
        .map_err(|e| disk("cannot keep the studio", &e))
}

/// The tenants that have a studio, by name.
#[must_use]
pub fn tenants(vhosts_root: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(tenants_dir(vhosts_root))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .filter(|n| TenantUsername::parse(n).is_ok())
                .map(str::to_owned)
        })
        .collect();
    out.sort();
    out
}

/// The studio's container runs, made for this host name. Returns what is kept about it.
async fn ensure_container(
    context: &TenantContext,
    tenant: &TenantUsername,
    host: &str,
) -> Result<TenantStudio, AgentError> {
    let root = &context.vhosts_root;
    let mut studio = match load(root, tenant.as_str()) {
        Some(s) => s,
        None => TenantStudio {
            proxy_secret: random_hex(32).map_err(|e| disk("cannot make a secret", &e))?,
            provisioning_token: random_hex(32).map_err(|e| disk("cannot make a secret", &e))?,
            secret_key: random_hex(32).map_err(|e| disk("cannot make a secret", &e))?,
            host: String::new(),
            connections: BTreeSet::new(),
        },
    };
    let docker = &context.docker;
    let container = container_name(tenant)?;
    let exists = match docker.inspect(&container).await {
        Ok(_) => true,
        Err(DockerError::NotFound) => false,
        Err(e) => return Err(docker_error(&e)),
    };
    if exists && studio.host != host {
        // Made for another address: its public address is fixed when it starts.
        match docker.remove(&container, true).await {
            Ok(()) | Err(DockerError::NotFound) => {}
            Err(e) => return Err(docker_error(&e)),
        }
    }
    if !exists || studio.host != host {
        let allowlist = Allowlist::embedded()
            .map_err(|e| AgentError::new(ErrorCode::Internal, format!("the image list: {e}")))?;
        let image = allowlist
            .current(Role::Studio)
            .map_err(|e| AgentError::new(ErrorCode::Internal, e.to_string()))?
            .clone();
        let image = pull_with_fallback(docker, &allowlist, &image).await?;
        let network = network_name(tenant).map_err(|e| invalid(&e.to_string()))?;
        docker
            .ensure_network(&network, false)
            .await
            .map_err(|e| docker_error(&e))?;
        let mut spec = ContainerSpec::new(container.clone(), image);
        spec.command = vec![
            "web".into(),
            "--connection-mode".into(),
            "managed-only".into(),
            "--base-path".into(),
            format!("/{}/", tenant.as_str()),
        ];
        spec.env.insert("TABULARIS_AUTH".into(), "proxy".into());
        spec.env.insert(
            "TABULARIS_WEB_PROXY_SECRET".into(),
            studio.proxy_secret.clone(),
        );
        spec.env.insert(
            "TABULARIS_PROVISIONING_TOKEN".into(),
            studio.provisioning_token.clone(),
        );
        spec.env
            .insert("TABULARIS_SECRET_KEY".into(), studio.secret_key.clone());
        spec.env
            .insert("TABULARIS_PUBLIC_URL".into(), format!("https://{host}"));
        // What Tabularis keeps lives in memory: the connections and their secrets are given to
        // it again at every sign-in, so nothing is lost that a sign-in does not bring back, and
        // no volume (whose owner the image's user would need) is needed.
        spec.env
            .insert("TABULARIS_DATA_DIR".into(), "/tmp/tabularis".into());
        spec.env.insert("HOME".into(), "/tmp/home".into());
        // The node's web server reaches it on the machine's loopback address (a port Docker
        // picks), as it reaches a site.
        spec.ports = vec![PublishedPort {
            container_port: PORT,
            host_port: 0,
            host_ip: std::net::IpAddr::from([127, 0, 0, 1]),
        }];
        spec.memory_bytes = 512 * MIB;
        spec.cpu_millis = 1000;
        spec.pids_limit = 256;
        spec.tmpfs = vec![Tmpfs {
            target: "/tmp".into(),
            size_bytes: 128 * MIB,
        }];
        spec.network = Network::Named(network);
        spec.restart = Restart::UnlessStopped;
        spec.role = Some("studio".into());
        match docker.create_container(&spec).await {
            Ok(_) | Err(DockerError::Conflict(_)) => {}
            Err(e) => return Err(docker_error(&e)),
        }
        studio.host = host.to_owned();
        // A new container knows no connections yet.
        studio.connections.clear();
    }
    docker
        .start(&container)
        .await
        .map_err(|e| docker_error(&e))?;
    save(root, tenant.as_str(), &studio)?;
    Ok(studio)
}

/// One connection for Tabularis's provisioning API.
#[derive(Debug, Serialize)]
struct Connection {
    reference: String,
    name: String,
    driver: &'static str,
    host: &'static str,
    port: u16,
    database: String,
    username: String,
    password: String,
}

/// Gives Tabularis these connections and takes away the others it was given before, from a
/// one-off container on the tenant's network (the studio image itself, which has curl).
async fn provision(
    context: &TenantContext,
    tenant: &TenantUsername,
    studio: &mut TenantStudio,
    connections: &[Connection],
) -> Result<(), AgentError> {
    let docker = &context.docker;
    let allowlist = Allowlist::embedded()
        .map_err(|e| AgentError::new(ErrorCode::Internal, format!("the image list: {e}")))?;
    let image = allowlist
        .current(Role::Studio)
        .map_err(|e| AgentError::new(ErrorCode::Internal, e.to_string()))?
        .clone();
    let image = pull_with_fallback(docker, &allowlist, &image).await?;
    let wanted: BTreeSet<String> = connections.iter().map(|c| c.reference.clone()).collect();
    let gone: Vec<String> = studio.connections.difference(&wanted).cloned().collect();
    let puts: Vec<serde_json::Value> = connections
        .iter()
        .map(|c| {
            serde_json::json!({
                "ref": c.reference,
                "body": {
                    "name": c.name,
                    "params": {
                        "driver": c.driver,
                        "host": c.host,
                        "port": c.port,
                        "database": c.database,
                        "username": c.username,
                        "password": c.password,
                        "read_only": false,
                    },
                },
            })
        })
        .collect();
    let target = container_name(tenant)?;
    let target = target.as_str();
    // The studio may still be starting: it is asked until it answers (a minute at most).
    let script = format!(
        r#"set -eu
url="http://{target}:{PORT}/api/v1/provisioning/connections"
auth="Authorization: Bearer $BP_TOKEN"
host="Host: $BP_HOST"
i=0
until curl -fsS -o /dev/null -H "$host" "http://{target}:{PORT}/healthz"; do
  i=$((i+1)); [ "$i" -lt 60 ] || {{ echo "the studio does not answer" >&2; exit 1; }}; sleep 1
done
k=1
for ref in $BP_REFS; do
  printf '%s\n' "$BP_BODIES" | sed -n "${{k}}p" \
    | curl -fsS -o /dev/null -X PUT -H "$auth" -H "$host" -H 'Content-Type: application/json' --data-binary @- "$url/$ref"
  k=$((k+1))
done
for ref in $BP_GONE; do
  curl -fsS -o /dev/null -X DELETE -H "$auth" -H "$host" "$url/$ref" || true
done
"#
    );
    let refs: Vec<&str> = puts.iter().filter_map(|p| p["ref"].as_str()).collect();
    let bodies: Vec<String> = puts.iter().map(|p| p["body"].to_string()).collect();
    let job = db::name(&format!("bp-{}-studioprov", tenant.as_str()))?;
    let _ = docker.remove(&job, true).await;
    let mut spec = ContainerSpec::new(job, image);
    spec.entrypoint = vec!["sh".into(), "-c".into(), script];
    spec.env
        .insert("BP_TOKEN".into(), studio.provisioning_token.clone());
    spec.env.insert("BP_HOST".into(), studio.host.clone());
    spec.env.insert("BP_REFS".into(), refs.join(" "));
    spec.env.insert("BP_BODIES".into(), bodies.join("\n"));
    spec.env.insert("BP_GONE".into(), gone.join(" "));
    spec.memory_bytes = 64 * MIB;
    spec.cpu_millis = 500;
    spec.pids_limit = 64;
    spec.tmpfs = vec![Tmpfs {
        target: "/tmp".into(),
        size_bytes: 8 * MIB,
    }];
    spec.network = Network::Named(network_name(tenant).map_err(|e| invalid(&e.to_string()))?);
    let result = docker
        .run_to_end(&spec, Duration::from_secs(120))
        .await
        .map_err(|e| docker_error(&e))?;
    if result.exit_code != 0 {
        let tail: String = result
            .output
            .chars()
            .rev()
            .take(300)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(failed(&format!(
            "the studio did not take the databases (exit code {}): {}",
            result.exit_code,
            tail.trim()
        ))
        .retryable());
    }
    studio.connections = wanted;
    Ok(())
}

fn check_hash(token_hash: &str) -> Result<(), AgentError> {
    if token_hash.len() == 64
        && token_hash
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(invalid("the token's hash is not 64 lower-case hex digits"))
    }
}

/// Who may sign in: the tenant's name or `admin:<name>`, plain characters only.
fn check_user(user: &str) -> Result<(), AgentError> {
    let plain = !user.is_empty()
        && user.len() <= 80
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'@'));
    if plain {
        Ok(())
    } else {
        Err(invalid(
            "the user's name has characters a header cannot carry",
        ))
    }
}

/// `open_studio`.
///
/// # Errors
/// [`AgentError`]: bad arguments (not retryable); Docker or a database server failing
/// (retryable).
pub async fn open_studio(context: Arc<TenantContext>, op: Operation) -> Result<Output, AgentError> {
    let Operation::OpenStudio {
        username,
        host,
        session_id,
        token_hash,
        session_minutes,
        user,
        mysql,
        postgres,
    } = op
    else {
        return Err(super::wrong_operation());
    };
    let tenant = TenantUsername::parse(&username).map_err(|e| invalid(&e.to_string()))?;
    let host = builtpanel_domain::Fqdn::parse(&host)
        .map_err(|e| invalid(&e.to_string()))?
        .as_str()
        .to_owned();
    check_hash(&token_hash)?;
    check_user(&user)?;
    if !(5..=720).contains(&session_minutes) {
        return Err(invalid("a session lasts 5 to 720 minutes"));
    }
    if mysql.len() + postgres.len() > 500 {
        return Err(invalid("too many databases"));
    }
    for database in mysql.iter().chain(&postgres) {
        builtpanel_domain::databases::check_identifier(database)
            .map_err(|e| invalid(&e.to_string()))?;
    }
    // Old sessions first, so a node does not collect accounts.
    sweep(&context).await;
    let mut studio = ensure_container(&context, &tenant, &host).await?;

    let session_ends = now() + i64::from(session_minutes) * 60 + LINK_SECS;
    let account = format!("dhst-{}", &session_id.simple().to_string()[..12]);
    let password =
        random_password().map_err(|e| failed(&format!("cannot make a password: {}", e.kind())))?;
    let accounts = accounts_dir(&context.vhosts_root);
    std::fs::create_dir_all(&accounts).map_err(|e| disk("cannot keep the session", &e))?;
    let mut connections = Vec::new();
    if !mysql.is_empty() {
        db::ensure_server(&context).await?;
        // The account is written down first: whatever happens next, the sweep finds it.
        std::fs::write(
            accounts.join(format!("mysql.{account}")),
            session_ends.to_string(),
        )
        .map_err(|e| disk("cannot keep the session", &e))?;
        let mut admin = db::root_connection(&context).await?;
        let hash: Option<String> = admin
            .exec_first("SELECT PASSWORD(?)", (&password,))
            .await
            .map_err(|e| failed(&server_words(&e)))?;
        let hash = hash
            .filter(|h| {
                h.len() == 41 && h.starts_with('*') && h[1..].bytes().all(|b| b.is_ascii_hexdigit())
            })
            .ok_or_else(|| failed("the database server gave no password hash"))?;
        admin
            .query_drop(format!("DROP USER IF EXISTS '{account}'@'%'"))
            .await
            .map_err(|e| failed(&server_words(&e)))?;
        admin
            .query_drop(format!(
                "CREATE USER '{account}'@'%' IDENTIFIED BY PASSWORD '{hash}' WITH MAX_USER_CONNECTIONS 10"
            ))
            .await
            .map_err(|e| failed(&server_words(&e)))?;
        let privileges = builtpanel_domain::databases::Access::All
            .privileges()
            .join(", ");
        for database in &mysql {
            admin
                .query_drop(format!(
                    "GRANT {privileges} ON `{database}`.* TO '{account}'@'%'"
                ))
                .await
                .map_err(|e| failed(&server_words(&e)))?;
            connections.push(Connection {
                reference: format!("mysql-{database}"),
                name: database.clone(),
                driver: "mysql",
                host: db::ALIAS,
                port: 3306,
                database: database.clone(),
                username: account.clone(),
                password: password.clone(),
            });
        }
        let _ = admin.disconnect().await;
    }
    if !postgres.is_empty() {
        let role = account.replace('-', "_");
        std::fs::write(
            accounts.join(format!("postgres.{role}")),
            session_ends.to_string(),
        )
        .map_err(|e| disk("cannot keep the session", &e))?;
        pg::studio_role(&context, &tenant, &role, &password, &postgres).await?;
        for database in &postgres {
            connections.push(Connection {
                reference: format!("postgres-{database}"),
                name: database.clone(),
                driver: "postgres",
                host: pg::ALIAS,
                port: 5432,
                database: database.clone(),
                username: role.clone(),
                password: password.clone(),
            });
        }
    }
    provision(&context, &tenant, &mut studio, &connections).await?;
    save(&context.vhosts_root, tenant.as_str(), &studio)?;

    let link_expires = now() + LINK_SECS;
    let signin = Signin {
        tenant: tenant.as_str().to_owned(),
        user,
        link_expires,
        session_ends,
    };
    let dir = sessions_dir(&context.vhosts_root);
    std::fs::create_dir_all(&dir).map_err(|e| disk("cannot keep the session", &e))?;
    let text = serde_json::to_string(&signin).map_err(|_| failed("cannot keep the session"))?;
    write_secret(&dir.join(&token_hash), &text).map_err(|e| disk("cannot keep the session", &e))?;
    Ok(Output::StudioOpened {
        link_expires_at: link_expires,
        path: format!("/{}/", tenant.as_str()),
    })
}

/// Drops the temporary accounts whose time is up, and removes links nobody used.
pub async fn sweep(context: &TenantContext) {
    let root = &context.vhosts_root;
    let mut mysql_due = Vec::new();
    let mut postgres_due = Vec::new();
    for item in std::fs::read_dir(accounts_dir(root))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = item.file_name().to_string_lossy().into_owned();
        let ends: i64 = std::fs::read_to_string(item.path())
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(0);
        if ends >= now() {
            continue;
        }
        let plain = |rest: &str, sep: char| {
            rest.len() == 17
                && rest.starts_with(&format!("dhst{sep}"))
                && rest[5..].bytes().all(|b| b.is_ascii_hexdigit())
        };
        if let Some(rest) = name.strip_prefix("mysql.")
            && plain(rest, '-')
        {
            mysql_due.push((rest.to_owned(), item.path()));
        } else if let Some(rest) = name.strip_prefix("postgres.")
            && plain(rest, '_')
        {
            postgres_due.push((rest.to_owned(), item.path()));
        }
    }
    if !mysql_due.is_empty()
        && let Ok(mut admin) = db::root_connection(context).await
    {
        for (name, path) in mysql_due {
            let _ = admin.query_drop(format!("KILL USER '{name}'@'%'")).await;
            if admin
                .query_drop(format!("DROP USER IF EXISTS '{name}'@'%'"))
                .await
                .is_ok()
            {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = admin.disconnect().await;
    }
    for (name, path) in postgres_due {
        if pg::drop_role(context, &name).await.is_ok() {
            let _ = std::fs::remove_file(path);
        }
    }
    for item in std::fs::read_dir(sessions_dir(root))
        .into_iter()
        .flatten()
        .flatten()
    {
        let old = std::fs::read_to_string(item.path())
            .ok()
            .and_then(|t| serde_json::from_str::<Signin>(&t).ok())
            .is_none_or(|s| s.link_expires + 60 < now());
        if old {
            let _ = std::fs::remove_file(item.path());
        }
    }
}

/// Runs [`sweep`] every half minute, for as long as the agent runs.
pub async fn sweep_forever(context: Arc<TenantContext>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        sweep(&context).await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_names_are_checked() {
        assert!(check_hash(&"a".repeat(64)).is_ok());
        for bad in ["A".repeat(64), "a".repeat(63), "g".repeat(64)] {
            assert!(check_hash(&bad).is_err(), "{bad}");
        }
        for ok in ["alice", "admin:root", "admin:jane.doe@example.com"] {
            assert!(check_user(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a b", "a\r\nX-Evil: 1", "ä"] {
            assert!(check_user(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_tenants_with_a_file_have_a_studio() {
        let dir = std::env::temp_dir().join(format!("bp-studio-test-{}", std::process::id()));
        let root = dir.join("vhosts");
        let _ = std::fs::remove_dir_all(&dir);
        let tenants_at = tenants_dir(&root);
        std::fs::create_dir_all(&tenants_at).unwrap();
        let studio = TenantStudio {
            proxy_secret: "p".repeat(64),
            provisioning_token: "t".repeat(64),
            secret_key: "k".repeat(64),
            host: "studio.example.com".into(),
            connections: BTreeSet::new(),
        };
        save(&root, "alice", &studio).unwrap();
        std::fs::write(tenants_at.join("Not A Tenant.json"), "{}").unwrap();
        assert_eq!(tenants(&root), ["alice"]);
        assert_eq!(load(&root, "alice"), Some(studio));
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(tenants_at.join("alice.json"))
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o777, 0o600, "only the agent reads the secrets");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
