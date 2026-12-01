//! Import from cPanel with the account's own login (Import from cPanel > Import with enduser
//! credentials).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | POST | `/api/v1/admin/migration/cpanel/user-import` | `admin.migration.manage` |
//!
//! No root and no SSH: the panel logs in to the account's cPanel (`https://<server>:2083`) the way
//! a browser does (`/login/?login_only=1`), reads the main domain, asks cPanel for a full backup in
//! the home folder (UAPI `Backup::fullbackup_to_homedir`), waits until the file is complete,
//! downloads it, removes it from the server, and hands it to the usual import (it is a cPanel
//! backup like any other).
//!
//! The password lives in memory only while the backup is made and fetched. The server's HTTPS
//! certificate is checked unless the administrator says it is self-signed (`insecure_tls`).

use std::{
    collections::BTreeSet,
    io::{Read as _, Write as _},
    net::IpAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use builtpanel_database::migration_transfers::{self as store, NewTransfer, Progress};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{Require, permissions::MigrationManage};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    MigrationState, MigrationTransferView, audit, exec, internal, plan_exists, remote, start, view,
};

/// How long cPanel may take to make the backup.
const BACKUP_WAIT: Duration = Duration::from_secs(12 * 60 * 60);
/// How often the home folder is looked at while the backup is made.
const POLL: Duration = Duration::from_secs(15);
/// How many looks in a row the file must keep its size to count as finished.
const STEADY: u32 = 3;
/// How long one request may take (a download is many reads, each within this).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// The route.
pub fn routes() -> Router<MigrationState> {
    Router::new().route(
        "/api/v1/admin/migration/cpanel/user-import",
        post(start_route),
    )
}

/// An import with the account's own cPanel login.
#[derive(Deserialize, ToSchema)]
pub struct CpanelUserImport {
    /// The cPanel server's host name or address.
    pub host: String,
    /// cPanel's HTTPS port (default 2083).
    #[serde(default)]
    pub port: Option<u16>,
    /// The cPanel account's user name.
    pub username: String,
    /// Its password. Kept in memory while the backup is made and fetched, nowhere else.
    #[schema(format = Password)]
    pub password: String,
    /// Do not check the server's certificate (a self-signed one). The password is then sent to
    /// whoever answers at that address.
    #[serde(default)]
    pub insecure_tls: bool,
    /// The account's name here (default: the same).
    #[serde(default)]
    pub tenant_username: Option<String>,
    /// The plan the account gets here.
    #[serde(default)]
    pub account_plan_id: Option<Uuid>,
    /// Use the plan here named like its cPanel package, when there is one.
    #[serde(default)]
    pub account_plan_by_name: bool,
    /// `fail` (default), `rename` or `skip`.
    #[serde(default)]
    pub on_conflict: Option<String>,
    /// Only plan (default `false`).
    #[serde(default)]
    pub dry_run: bool,
}

/// Why talking to cPanel failed. The text never holds the password.
#[derive(Debug)]
enum CpError {
    Login,
    Tls(String),
    Connect(String),
    Api(String),
    TooBig(u64),
    Local(String),
}

impl std::fmt::Display for CpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Login => write!(f, "cPanel refused the login"),
            Self::Tls(m) => write!(
                f,
                "the server's certificate could not be checked ({m}); use its host name, or say the certificate is self-signed"
            ),
            Self::Connect(m) => write!(f, "cPanel could not be reached: {m}"),
            Self::Api(m) => write!(f, "cPanel said: {m}"),
            Self::TooBig(n) => write!(f, "the backup is more than {n} bytes, more than is allowed"),
            Self::Local(m) => write!(f, "the backup could not be saved: {m}"),
        }
    }
}

fn transport(e: ureq::Error) -> CpError {
    let text = e.to_string();
    if text.to_ascii_lowercase().contains("certificate") || matches!(e, ureq::Error::Tls(_)) {
        CpError::Tls(text)
    } else {
        CpError::Connect(text)
    }
}

/// A logged-in cPanel session.
#[derive(Clone)]
struct Session {
    agent: ureq::Agent,
    /// `https://host:2083`.
    base: String,
    /// `/cpsess0123456789`.
    token: String,
    /// `cpsession=...`.
    cookie: String,
    user: String,
}

impl Session {
    fn login(
        base: String,
        user: &str,
        password: &SecretString,
        insecure: bool,
    ) -> Result<Self, CpError> {
        let tls = ureq::tls::TlsConfig::builder()
            .disable_verification(insecure)
            .build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        let mut resp = agent
            .post(format!("{base}/login/?login_only=1"))
            .send_form([("user", user), ("pass", password.expose_secret())])
            .map_err(transport)?;
        if resp.status() == 401 || resp.status() == 403 {
            return Err(CpError::Login);
        }
        let cookie = resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with("cpsession="))
            .and_then(|v| v.split(';').next())
            .map(str::to_owned);
        let body: Value = resp
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .read_json()
            .map_err(|e| CpError::Api(format!("the login answer is not cPanel's: {e}")))?;
        if body["status"].as_i64() != Some(1) {
            return Err(CpError::Login);
        }
        let token = body["security_token"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let (Some(cookie), true) = (cookie, token.starts_with("/cpsess")) else {
            return Err(CpError::Api("the login answer has no session".to_owned()));
        };
        Ok(Self {
            agent,
            base,
            token,
            cookie,
            user: user.to_owned(),
        })
    }

    /// A UAPI call; answers `data`.
    fn uapi(&self, module: &str, func: &str, params: &[(&str, &str)]) -> Result<Value, CpError> {
        let mut req = self
            .agent
            .get(format!(
                "{}{}/execute/{module}/{func}",
                self.base, self.token
            ))
            .header("Cookie", &self.cookie);
        for (k, v) in params {
            req = req.query(*k, *v);
        }
        let mut resp = req.call().map_err(transport)?;
        if resp.status() == 401 || resp.status() == 403 {
            return Err(CpError::Login);
        }
        let body: Value = resp
            .body_mut()
            .with_config()
            .limit(16 * 1024 * 1024)
            .read_json()
            .map_err(|e| CpError::Api(format!("{module}::{func} gave no JSON: {e}")))?;
        if body["status"].as_i64() != Some(1) {
            let errors = body["errors"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .unwrap_or_default();
            return Err(CpError::Api(format!("{module}::{func}: {errors}")));
        }
        Ok(body["data"].clone())
    }

    fn main_domain(&self) -> Result<String, CpError> {
        let data = self.uapi("DomainInfo", "list_domains", &[])?;
        data["main_domain"]
            .as_str()
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .ok_or_else(|| CpError::Api("the account has no main domain".to_owned()))
    }

    fn home(&self) -> String {
        self.uapi("Variables", "get_user_information", &[("name", "home")])
            .ok()
            .and_then(|d| d["home"].as_str().map(str::to_owned))
            .filter(|h| h.starts_with('/') && !h.contains(".."))
            .unwrap_or_else(|| format!("/home/{}", self.user))
    }

    /// The files and folders of the home folder: name to (size, is a folder).
    fn home_entries(&self, home: &str) -> Result<Vec<(String, u64, bool)>, CpError> {
        let data = self.uapi(
            "Fileman",
            "list_files",
            &[("dir", home), ("types", "file|dir"), ("include_mime", "0")],
        )?;
        Ok(data
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|f| {
                        let name = f["file"].as_str()?.to_owned();
                        let size = match &f["size"] {
                            Value::Number(n) => n.as_u64().unwrap_or(0),
                            Value::String(s) => s.parse().unwrap_or(0),
                            _ => 0,
                        };
                        let dir = f["type"].as_str() == Some("dir");
                        Some((name, size, dir))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Streams a file of the account to `dest`.
    fn download(&self, path: &str, dest: &std::path::Path, max: u64) -> Result<u64, CpError> {
        let mut resp = self
            .agent
            .get(format!("{}{}/download", self.base, self.token))
            .query("skipencode", "1")
            .query("file", path)
            .header("Cookie", &self.cookie)
            .config()
            .timeout_global(None)
            .timeout_recv_body(Some(REQUEST_TIMEOUT))
            .build()
            .call()
            .map_err(transport)?;
        if resp.status() != 200 {
            return Err(CpError::Api(format!(
                "the download answered {}",
                resp.status()
            )));
        }
        let mut reader = resp
            .body_mut()
            .with_config()
            .limit(max.saturating_add(1))
            .reader();
        let mut out = std::fs::File::create(dest).map_err(|e| CpError::Local(e.to_string()))?;
        let mut buf = vec![0_u8; 256 * 1024];
        let mut saved = 0_u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| CpError::Connect(e.to_string()))?;
            if n == 0 {
                break;
            }
            saved += n as u64;
            if saved > max {
                return Err(CpError::TooBig(max));
            }
            out.write_all(&buf[..n])
                .map_err(|e| CpError::Local(e.to_string()))?;
        }
        out.flush().map_err(|e| CpError::Local(e.to_string()))?;
        Ok(saved)
    }

    /// Removes a file of the account (cPanel API 2 `Fileman::fileop`).
    fn remove(&self, path: &str) -> Result<(), CpError> {
        let resp = self
            .agent
            .get(format!("{}{}/json-api/cpanel", self.base, self.token))
            .query("cpanel_jsonapi_user", &self.user)
            .query("cpanel_jsonapi_apiversion", "2")
            .query("cpanel_jsonapi_module", "Fileman")
            .query("cpanel_jsonapi_func", "fileop")
            .query("op", "unlink")
            .query("sourcefiles", path)
            .header("Cookie", &self.cookie)
            .call()
            .map_err(transport)?;
        if resp.status() == 200 {
            Ok(())
        } else {
            Err(CpError::Api(format!("removing answered {}", resp.status())))
        }
    }
}

/// Whether `name` is one of cPanel's backup files of `user` (`backup-<date>_<user>.tar.gz`).
fn is_backup_of(name: &str, user: &str) -> bool {
    name.starts_with("backup-") && name.ends_with(&format!("_{user}.tar.gz"))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, CpError> + Send + 'static,
) -> Result<T, CpError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| CpError::Local(e.to_string()))?
}

fn cp_error(e: &CpError) -> AppError {
    match e {
        CpError::Login => AppError::conflict("login_refused", e.to_string()),
        CpError::Tls(_) => AppError::conflict("certificate_not_trusted", e.to_string()),
        _ => AppError::conflict("server_unreachable", e.to_string()),
    }
}

/// Start an import with the account's own cPanel login: the account's main domain is read at
/// once (so a wrong login fails here), then the backup is made, fetched and imported in the
/// background.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/cpanel/user-import", tag = "migration",
    operation_id = "importCpanelAccountWithItsLogin", security(("session" = [])),
    request_body = CpanelUserImport,
    responses(
        (status = 201, description = "The transfer, under way", body = MigrationTransferView),
        (status = 409, description = "`login_refused`, `certificate_not_trusted`, `server_unreachable` or `import_unavailable`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn start_route(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<CpanelUserImport>,
) -> Result<(StatusCode, Json<MigrationTransferView>), AppError> {
    let mut errors = Vec::new();
    let host = req.host.trim().to_owned();
    if host.is_empty()
        || host.len() > 253
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        errors.push(FieldError::new(
            "host",
            "invalid_host",
            "Use a host name or an address.",
        ));
    }
    let port = req.port.unwrap_or(2083);
    if port == 0 {
        errors.push(FieldError::new(
            "port",
            "invalid_port",
            "Use a port from 1 to 65535.",
        ));
    }
    let user = req.username.trim().to_owned();
    if user.is_empty()
        || user.len() > 32
        || !user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        errors.push(FieldError::new(
            "username",
            "invalid_user",
            "Use the cPanel account's user name.",
        ));
    }
    if req.password.is_empty() || req.password.len() > 1024 {
        errors.push(FieldError::new(
            "password",
            "invalid_password",
            "Give the account's password.",
        ));
    }
    let here = req
        .tenant_username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| user.replace('_', ""), str::to_ascii_lowercase);
    if builtpanel_domain::TenantUsername::parse(&here).is_err() {
        errors.push(FieldError::new(
            "tenant_username",
            "invalid_username",
            "Use 3 to 32 lower-case letters and digits, starting with a letter.",
        ));
    }
    let policy = req.on_conflict.as_deref().unwrap_or("fail").to_owned();
    if !matches!(policy.as_str(), "fail" | "rename" | "skip") {
        errors.push(FieldError::new(
            "on_conflict",
            "invalid_policy",
            "Use fail, rename or skip.",
        ));
    }
    if let Some(plan) = req.account_plan_id
        && !plan_exists(&state.db, plan).await?
    {
        errors.push(FieldError::new(
            "account_plan_id",
            "unknown_plan",
            "There is no such plan.",
        ));
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    if !req.dry_run && state.loopback.0.get().is_none() {
        return Err(AppError::conflict(
            "import_unavailable",
            "This panel cannot run imports.",
        ));
    }
    // Only a server on the network: not this machine, not a metadata service.
    let addrs: Vec<IpAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|e| cp_error(&CpError::Connect(e.to_string())))?
        .map(|a| a.ip())
        .collect();
    if addrs.is_empty()
        || !addrs
            .iter()
            .all(|ip| remote::allowed(*ip, state.allow_local_sources))
    {
        return Err(AppError::validation(vec![FieldError::new(
            "host",
            "address_refused",
            "This address cannot be used: it is this machine or not a server address.",
        )]));
    }
    // A test server on this machine speaks plain HTTP (only when tests allow local addresses).
    let scheme = if state.allow_local_sources && addrs.iter().all(IpAddr::is_loopback) {
        "http"
    } else {
        "https"
    };
    let host_part = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let base = format!("{scheme}://{host_part}:{port}");
    let password = SecretString::from(req.password.clone());
    let (insecure, u, b, p) = (
        req.insecure_tls,
        user.clone(),
        base.clone(),
        password.clone(),
    );
    let (session, domain) = blocking(move || {
        let s = Session::login(b, &u, &p, insecure)?;
        let d = s.main_domain()?;
        Ok((s, d))
    })
    .await
    .map_err(|e| cp_error(&e))?;
    if builtpanel_domain::Fqdn::parse(&domain).is_err() {
        return Err(cp_error(&CpError::Api(format!(
            "`{domain}` cannot be a domain here"
        ))));
    }
    let t = store::insert(
        &state.db,
        &NewTransfer {
            source_type: "cpanel",
            source_host: Some(&host),
            backup_file: &format!("cpanel-{}.tar.gz", Uuid::new_v4().simple()),
            tenant_username: &here,
            target_domain: &domain,
            dry_run: req.dry_run,
            on_conflict: &policy,
            created_by: who.account_id(),
            account_plan_id: req.account_plan_id,
            account_plan_by_name: req.account_plan_by_name,
        },
    )
    .await
    .map_err(internal)?;
    store::set_progress(
        &state.db,
        t.id,
        &Progress {
            status: "running",
            progress_percent: 0,
            current_step: "cPanel is making the backup",
            size_bytes: None,
            steps: &json!([]),
            plan: None,
            error_message: None,
        },
    )
    .await
    .map_err(internal)?;
    let _ = store::append_log(
        &state.db,
        t.id,
        &[
            format!("Admin import started: cPanel account {user} on {host} becomes {here}."),
            format!("Logged in to cPanel at {base}; the main domain is {domain}."),
        ],
    )
    .await;
    builtpanel_audit::insert(
        &state.db,
        &audit("migration.cpanel_user_import", &who, t.id),
    )
    .await
    .map_err(internal)?;
    let done = store::get(&state.db, t.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::not_found("transfer"))?;
    tokio::spawn(fetch_then_import(state.clone(), done.clone(), session));
    Ok((StatusCode::CREATED, Json(view(done))))
}

async fn log(state: &MigrationState, id: Uuid, line: impl Into<String>) {
    let _ = store::append_log(&state.db, id, &[line.into()]).await;
}

async fn cancelled(state: &MigrationState, id: Uuid) -> bool {
    !matches!(store::get(&state.db, id).await, Ok(Some(t)) if t.status == "running")
}

/// Has cPanel make the backup, fetches it, removes it there and starts the import.
async fn fetch_then_import(state: MigrationState, t: store::Transfer, session: Session) {
    match fetch(&state, &t, session).await {
        Ok(true) => {
            if start(&state, &t).await.is_err() {
                exec::fail_transfer(&state, &t, "the plan could not be made").await;
            }
        }
        Ok(false) => log(&state, t.id, "Cancelled.").await,
        Err(e) => exec::fail_transfer(&state, &t, &e.to_string()).await,
    }
}

async fn fetch(
    state: &MigrationState,
    t: &store::Transfer,
    session: Session,
) -> Result<bool, CpError> {
    let s = session.clone();
    let home = blocking(move || Ok(s.home())).await?;
    let user = session.user.clone();
    let s = session.clone();
    let h = home.clone();
    let before: BTreeSet<String> = blocking(move || s.home_entries(&h))
        .await?
        .into_iter()
        .map(|(name, _, _)| name)
        .collect();
    let s = session.clone();
    blocking(move || s.uapi("Backup", "fullbackup_to_homedir", &[]).map(|_| ())).await?;
    log(
        state,
        t.id,
        "cPanel is making a full backup of the account.",
    )
    .await;

    // Tests (which may use this machine) do not wait the real interval.
    let poll = if state.allow_local_sources {
        Duration::from_millis(100)
    } else {
        POLL
    };
    let started = Instant::now();
    let mut last: Option<(String, u64)> = None;
    let mut steady = 0;
    let file = loop {
        tokio::time::sleep(poll).await;
        if cancelled(state, t.id).await {
            return Ok(false);
        }
        if started.elapsed() > BACKUP_WAIT {
            return Err(CpError::Api(
                "the backup was not finished in time".to_owned(),
            ));
        }
        let (s, h) = (session.clone(), home.clone());
        let entries = blocking(move || s.home_entries(&h)).await?;
        let found = entries
            .iter()
            .filter(|(name, _, dir)| !dir && is_backup_of(name, &user) && !before.contains(name))
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(name, size, _)| (name.clone(), *size));
        let Some((name, size)) = found else { continue };
        // cPanel works in a folder of that name (without `.tar.gz`) until the archive is done.
        let working = name.trim_end_matches(".tar.gz");
        let busy = entries.iter().any(|(n, _, dir)| *dir && n == working);
        if !busy && size > 0 && last.as_ref() == Some(&(name.clone(), size)) {
            steady += 1;
        } else {
            steady = 0;
        }
        if last.as_ref().map(|l| &l.0) != Some(&name) {
            log(state, t.id, format!("The backup is being written: {name}.")).await;
        }
        last = Some((name.clone(), size));
        if steady >= STEADY {
            break name;
        }
    };
    let path = format!("{}/{file}", home.trim_end_matches('/'));
    log(
        state,
        t.id,
        format!("The backup is ready; downloading {file}."),
    )
    .await;
    let _ = store::set_progress(
        &state.db,
        t.id,
        &Progress {
            status: "running",
            progress_percent: 0,
            current_step: "Downloading the backup",
            size_bytes: None,
            steps: &json!([]),
            plan: None,
            error_message: None,
        },
    )
    .await;
    let _ = tokio::fs::create_dir_all(state.spool_dir.join("migration")).await;
    let dest: PathBuf = state.spool_dir.join("migration").join(&t.backup_file);
    let (s, p, d, max) = (
        session.clone(),
        path.clone(),
        dest.clone(),
        state.max_backup_bytes,
    );
    let got = blocking(move || s.download(&p, &d, max)).await;
    // The backup holds the account's data: it does not stay on the server.
    let s = session.clone();
    let p = path.clone();
    match blocking(move || s.remove(&p)).await {
        Ok(()) => {
            log(
                state,
                t.id,
                "The backup was removed from the cPanel server.",
            )
            .await
        }
        Err(e) => {
            log(
                state,
                t.id,
                format!("The backup could not be removed from the cPanel server ({e}); remove {path} by hand."),
            )
            .await;
        }
    }
    match got {
        Ok(bytes) => {
            log(
                state,
                t.id,
                format!("Received {bytes} byte(s). Starting the import."),
            )
            .await;
            Ok(true)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&dest).await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_accounts_backups_are_picked() {
        assert!(is_backup_of(
            "backup-12.1.2026_10-00-01_alice.tar.gz",
            "alice"
        ));
        assert!(!is_backup_of(
            "backup-12.1.2026_10-00-01_alice2.tar.gz",
            "alice"
        ));
        assert!(!is_backup_of("backup-12.1.2026_10-00-01_alice", "alice"));
        assert!(!is_backup_of("cpmove-alice.tar.gz", "alice"));
    }

    #[test]
    fn errors_never_hold_the_password() {
        assert_eq!(CpError::Login.to_string(), "cPanel refused the login");
    }
}
