//! DirectAdmin's own backups, and the import with the account's own DirectAdmin login (Import
//! from DirectAdmin > Import with enduser credentials, Import from backup).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | POST | `/api/v1/admin/migration/directadmin/user-import` | `admin.migration.manage` |
//!
//! A backup DirectAdmin made (`.tar.zst` or `.tar.gz`, with `backup/user.conf`) is first turned
//! into the export layout the reader knows ([`builtpanel_import::directadmin::convert_backup`]);
//! the transfer then points at the converted file. An export made over SSH is used as it is.
//!
//! With the account's login, no root and no SSH are needed: the panel talks to DirectAdmin's
//! API (`https://<server>:2222`, HTTP basic login) the way its own tools do. It asks for a site
//! backup (`CMD_API_SITE_BACKUP`), or with `use_existing_backup` takes the newest one already in
//! `~/backups`, waits until the file stops growing, downloads it, removes the one it had made,
//! and hands it to the conversion and the usual import.
//!
//! The password lives in memory only while the backup is made and fetched. The server's HTTPS
//! certificate is checked unless the administrator says it is self-signed (`insecure_tls`).
//!
//! Only DirectAdmin's documented behaviour and data layout were used, no DirectAdmin code.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufReader, BufWriter, Read as _, Write as _},
    net::IpAddr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use builtpanel_database::migration_transfers::{self as store, NewTransfer, Progress, Transfer};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{Require, permissions::MigrationManage};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    MigrationState, MigrationTransferView, audit, exec, internal, plan_exists, plan_transfer,
    remote, view,
};

/// How long DirectAdmin may take to make the backup.
const BACKUP_WAIT: Duration = Duration::from_secs(12 * 60 * 60);
/// How often `~/backups` is looked at while the backup is made.
const POLL: Duration = Duration::from_secs(15);
/// How many looks in a row the file must keep its size to count as finished.
const STEADY: u32 = 3;
/// How long one request may take (a download is many reads, each within this).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// What the site backup holds: everything DirectAdmin can put in it.
const BACKUP_PARTS: [&str; 13] = [
    "domain",
    "subdomain",
    "email",
    "forwarder",
    "autoresponder",
    "vacation",
    "list",
    "emailsettings",
    "ftp",
    "ftpsettings",
    "database",
    "database_data",
    "email_data",
];

/// What DirectAdmin listed for an account before its backup was made.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Expected {
    databases: BTreeSet<String>,
    mailboxes: BTreeSet<String>,
}

/// The lists of the transfers under way, until their backup is converted.
static EXPECTED: std::sync::LazyLock<std::sync::Mutex<BTreeMap<Uuid, Expected>>> =
    std::sync::LazyLock::new(Default::default);

/// What DirectAdmin lists that the backup does not hold.
fn missing(expected: &Expected, got: &builtpanel_import::directadmin::Converted) -> Vec<String> {
    let mut out = Vec::new();
    let dbs: Vec<&str> = expected
        .databases
        .difference(&got.databases)
        .map(String::as_str)
        .collect();
    if !dbs.is_empty() {
        out.push(format!(
            "Warning: DirectAdmin lists database(s) the backup has no dump of: {}.",
            dbs.join(", ")
        ));
    }
    let boxes: Vec<&str> = expected
        .mailboxes
        .difference(&got.mailboxes)
        .map(String::as_str)
        .collect();
    if !boxes.is_empty() {
        out.push(format!(
            "Warning: DirectAdmin lists mailbox(es) the backup does not have: {}.",
            boxes.join(", ")
        ));
    }
    out
}

/// The route.
pub fn routes() -> Router<MigrationState> {
    Router::new().route(
        "/api/v1/admin/migration/directadmin/user-import",
        post(start_route),
    )
}

// ------------------------------------------------------------------------- conversion

/// Plans (and for a real import, runs) a DirectAdmin transfer in the background, converting a
/// backup DirectAdmin made first.
pub(crate) fn start(state: MigrationState, t: Transfer) {
    tokio::spawn(async move {
        let t = match convert(&state, &t).await {
            Ok(Some(t)) => t,
            Ok(None) => return,
            Err(e) => {
                exec::fail_transfer(&state, &t, &e).await;
                return;
            }
        };
        match plan_transfer(&state, &t).await {
            Ok(true) => exec::run(state.clone(), t.id).await,
            Ok(false) => {}
            Err(_) => exec::fail_transfer(&state, &t, "the plan could not be made").await,
        }
    });
}

async fn log(state: &MigrationState, id: Uuid, line: impl Into<String>) {
    let _ = store::append_log(&state.db, id, &[line.into()]).await;
}

async fn running(state: &MigrationState, id: Uuid) -> bool {
    matches!(store::get(&state.db, id).await, Ok(Some(t)) if t.status == "running" || t.status == "pending")
}

async fn progress(state: &MigrationState, id: Uuid, step: &str) {
    let _ = store::set_progress(
        &state.db,
        id,
        &Progress {
            status: "running",
            progress_percent: 0,
            current_step: step,
            size_bytes: None,
            steps: &json!([]),
            plan: None,
            error_message: None,
        },
    )
    .await;
}

/// Converts the transfer's file when DirectAdmin made it; answers the transfer as it is then,
/// or `None` when it was cancelled meanwhile.
async fn convert(state: &MigrationState, t: &Transfer) -> Result<Option<Transfer>, String> {
    let dir = state.spool_dir.join("migration");
    let src = dir.join(&t.backup_file);
    let probe = src.clone();
    let native = tokio::task::spawn_blocking(move || {
        File::open(&probe).map(|f| builtpanel_import::directadmin::is_backup(BufReader::new(f)))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|_| "the backup file is not in the import folder".to_owned())?;
    if !native {
        return Ok(Some(t.clone()));
    }
    progress(state, t.id, "Converting the DirectAdmin backup").await;
    log(
        state,
        t.id,
        "The file is a backup DirectAdmin made; converting it.",
    )
    .await;
    let name = format!("da-{}.tar.gz", Uuid::new_v4().simple());
    let dest = dir.join(&name);
    let (s, d) = (src.clone(), dest.clone());
    let done = tokio::task::spawn_blocking(move || {
        let out = File::create(&d).map_err(|e| e.to_string())?;
        builtpanel_import::directadmin::convert_backup(
            || File::open(&s).map(BufReader::new),
            BufWriter::new(out),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?;
    let done = match done {
        Ok(d) => d,
        Err(e) => {
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(format!(
                "the DirectAdmin backup could not be converted: {e}"
            ));
        }
    };
    // The domain of a fetched backup was a guess from the domain list; the backup knows.
    let domain = match (&done.main_domain, &t.source_host) {
        (Some(main), Some(_)) => main.clone(),
        _ => t.target_domain.clone(),
    };
    store::set_source(&state.db, t.id, &name, &t.tenant_username, &domain)
        .await
        .map_err(|e| e.to_string())?;
    log(
        state,
        t.id,
        format!(
            "Converted the backup of {}: {} entries, {} byte(s) of files.",
            done.user, done.entries, done.bytes
        ),
    )
    .await;
    let expected = EXPECTED.lock().ok().and_then(|mut m| m.remove(&t.id));
    if let Some(expected) = expected {
        let gaps = missing(&expected, &done);
        if gaps.is_empty() {
            log(
                state,
                t.id,
                format!(
                    "The backup holds every database ({}) and mailbox ({}) DirectAdmin lists.",
                    expected.databases.len(),
                    expected.mailboxes.len()
                ),
            )
            .await;
        }
        for line in gaps {
            log(state, t.id, line).await;
        }
    }
    // A file this panel fetched does not stay twice; one the administrator put there does.
    if t.source_host.is_some() {
        let _ = tokio::fs::remove_file(&src).await;
    }
    if !running(state, t.id).await {
        log(state, t.id, "Cancelled.").await;
        return Ok(None);
    }
    store::get(&state.db, t.id)
        .await
        .map_err(|e| e.to_string())?
        .map(Some)
        .ok_or_else(|| "the transfer is gone".to_owned())
}

/// The account's user name and main domain in a backup DirectAdmin made, read from the file in
/// the import folder (`None` when it is not such a backup).
pub(crate) async fn owner(path: PathBuf) -> Option<(String, Option<String>)> {
    tokio::task::spawn_blocking(move || {
        let f = File::open(&path).ok()?;
        builtpanel_import::directadmin::backup_owner(BufReader::new(f)).ok()
    })
    .await
    .ok()
    .flatten()
}

/// A DirectAdmin user name as an account name here.
pub(crate) fn tenant_name(user: &str) -> String {
    user.to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

// ----------------------------------------------------------------- the account's own login

/// An import with the account's own DirectAdmin login.
#[derive(Deserialize, ToSchema)]
pub struct DirectadminUserImport {
    /// The DirectAdmin server's host name or address.
    pub host: String,
    /// DirectAdmin's port (default 2222).
    #[serde(default)]
    pub port: Option<u16>,
    /// The DirectAdmin account's user name.
    pub username: String,
    /// Its password (or a login key). Kept in memory while the backup is made and fetched.
    #[schema(format = Password)]
    pub password: String,
    /// Do not check the server's certificate (a self-signed one). The password is then sent to
    /// whoever answers at that address.
    #[serde(default)]
    pub insecure_tls: bool,
    /// Take the newest backup already in the account's `backups` folder (`.tar.zst` or
    /// `.tar.gz`) instead of having DirectAdmin make one.
    #[serde(default)]
    pub use_existing_backup: bool,
    /// The account's name here (default: the same, without characters not allowed here).
    #[serde(default)]
    pub tenant_username: Option<String>,
    /// The plan the account gets here.
    #[serde(default)]
    pub account_plan_id: Option<Uuid>,
    /// Use the plan here named like its DirectAdmin package, when there is one.
    #[serde(default)]
    pub account_plan_by_name: bool,
    /// `fail` (default), `rename` or `skip`.
    #[serde(default)]
    pub on_conflict: Option<String>,
    /// Only plan (default `false`).
    #[serde(default)]
    pub dry_run: bool,
}

/// Why talking to DirectAdmin failed. The text never holds the password.
#[derive(Debug)]
enum DaError {
    Login,
    Tls(String),
    Connect(String),
    Api(String),
    TooBig(u64),
    Local(String),
}

impl std::fmt::Display for DaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Login => write!(f, "DirectAdmin refused the login"),
            Self::Tls(m) => write!(
                f,
                "the server's certificate could not be checked ({m}); use its host name, or say the certificate is self-signed"
            ),
            Self::Connect(m) => write!(f, "DirectAdmin could not be reached: {m}"),
            Self::Api(m) => write!(f, "DirectAdmin said: {m}"),
            Self::TooBig(n) => write!(f, "the backup is more than {n} bytes, more than is allowed"),
            Self::Local(m) => write!(f, "the backup could not be saved: {m}"),
        }
    }
}

fn transport(e: ureq::Error) -> DaError {
    let text = e.to_string();
    if text.to_ascii_lowercase().contains("certificate") || matches!(e, ureq::Error::Tls(_)) {
        DaError::Tls(text)
    } else {
        DaError::Connect(text)
    }
}

fn base64(input: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(ABC[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `%41` and `+` back to what they stand for.
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// DirectAdmin's `a=1&b=2` answers.
fn form(text: &str) -> Vec<(String, String)> {
    text.trim()
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (url_decode(k), url_decode(v)),
            None => (url_decode(p), String::new()),
        })
        .collect()
}

/// A backup file in `~/backups`, as DirectAdmin's file list names it.
fn is_backup_file(name: &str) -> bool {
    !name.contains('/')
        && !name.starts_with('.')
        && [".tar.zst", ".tar.gz", ".tgz", ".tar"]
            .iter()
            .any(|s| name.ends_with(s))
}

/// The backups in a `CMD_API_FILE_MANAGER` answer for `/backups`: name to (size, time).
///
/// Each file is `<path>=path=<name>&type=file&size=<bytes>&date=<unix time>&...`; the
/// attributes come URL-encoded inside the value, or (as some versions write it) as further
/// top-level pairs after the path's. Both are read.
fn backups_in(answer: &str) -> BTreeMap<String, (u64, i64)> {
    let mut files: Vec<(String, BTreeMap<String, String>)> = Vec::new();
    for (key, value) in form(answer) {
        let attrs: BTreeMap<String, String> = form(&value).into_iter().collect();
        let is_file_key = key.contains('/') || is_backup_file(&key);
        if is_file_key {
            files.push((key, attrs));
        } else if let Some((_, last)) = files.last_mut() {
            // A flat answer: this attribute belongs to the file named last.
            last.insert(key, value);
        }
    }
    files
        .into_iter()
        .filter_map(|(key, attrs)| {
            let from_key = key.rsplit('/').next().unwrap_or_default().to_owned();
            let name = attrs
                .get("path")
                .map(|p| p.rsplit('/').next().unwrap_or_default().to_owned())
                .filter(|p| is_backup_file(p))
                .unwrap_or(from_key);
            if !is_backup_file(&name) {
                return None;
            }
            if attrs.get("type").is_some_and(|t| t != "file") {
                return None;
            }
            let size = attrs.get("size").and_then(|s| s.parse().ok()).unwrap_or(0);
            let time = ["date", "mtime"]
                .iter()
                .find_map(|k| attrs.get(*k).and_then(|v| v.parse().ok()))
                .unwrap_or(0);
            Some((name, (size, time)))
        })
        .collect()
}

/// The values of `list[]` in an answer.
fn list_of(text: &str) -> Vec<String> {
    form(text)
        .into_iter()
        .filter(|(k, _)| k == "list[]" || k == "list")
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .collect()
}

/// Whether the start of a file is an archive (tar, gzip or zstd), not a page.
fn looks_like_archive(head: &[u8]) -> bool {
    head.starts_with(&[0x1f, 0x8b])
        || head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
        || head.get(257..262) == Some(b"ustar")
}

/// A DirectAdmin account's API.
#[derive(Clone)]
struct Session {
    agent: ureq::Agent,
    /// `https://host:2222`.
    base: String,
    /// `Basic ...`.
    auth: SecretString,
}

impl Session {
    fn new(base: String, user: &str, password: &SecretString, insecure: bool) -> Self {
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
        let auth = SecretString::from(format!(
            "Basic {}",
            base64(format!("{user}:{}", password.expose_secret()).as_bytes())
        ));
        Self { agent, base, auth }
    }

    /// Reads an answer of the API; a login page or `401` is a refused login.
    fn answer(mut resp: ureq::http::Response<ureq::Body>) -> Result<String, DaError> {
        if resp.status() == 401 || resp.status() == 403 {
            return Err(DaError::Login);
        }
        if resp.status().is_redirection() {
            return Err(DaError::Login);
        }
        let text = resp
            .body_mut()
            .with_config()
            .limit(16 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| DaError::Connect(e.to_string()))?;
        if text.trim_start().starts_with('<') {
            // DirectAdmin answers a call it did not accept with its login page.
            return Err(DaError::Login);
        }
        let fields: BTreeMap<String, String> = form(&text).into_iter().collect();
        if fields.get("error").map(String::as_str) == Some("1") {
            let what = [fields.get("text"), fields.get("details")]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(": ");
            return Err(DaError::Api(if what.is_empty() {
                "the call failed".to_owned()
            } else {
                what
            }));
        }
        if !resp.status().is_success() {
            return Err(DaError::Api(format!("the call answered {}", resp.status())));
        }
        Ok(text)
    }

    fn get(&self, cmd: &str, params: &[(&str, &str)]) -> Result<String, DaError> {
        let mut req = self
            .agent
            .get(format!("{}/{cmd}", self.base))
            .header("Authorization", self.auth.expose_secret());
        for (k, v) in params {
            req = req.query(*k, *v);
        }
        Self::answer(req.call().map_err(transport)?)
    }

    fn post(&self, cmd: &str, params: &[(&str, &str)]) -> Result<String, DaError> {
        let resp = self
            .agent
            .post(format!("{}/{cmd}", self.base))
            .header("Authorization", self.auth.expose_secret())
            .send_form(params.iter().copied())
            .map_err(transport)?;
        Self::answer(resp)
    }

    /// The account's domains (`CMD_API_SHOW_DOMAINS`); a wrong login fails here.
    fn domains(&self) -> Result<Vec<String>, DaError> {
        let text = self.get("CMD_API_SHOW_DOMAINS", &[])?;
        Ok(list_of(&text)
            .into_iter()
            .map(|d| d.to_ascii_lowercase())
            .collect())
    }

    /// What DirectAdmin lists for the account: its databases and mailboxes (`local@domain`).
    /// Used to tell whether the backup holds all of it; `None` when the lists cannot be read.
    fn expected(&self, domains: &[String]) -> Option<Expected> {
        let databases = list_of(&self.get("CMD_API_DATABASES", &[]).ok()?)
            .into_iter()
            .collect();
        let mut mailboxes = BTreeSet::new();
        for d in domains {
            let text = self
                .get("CMD_API_POP", &[("action", "list"), ("domain", d)])
                .ok()?;
            for local in list_of(&text) {
                mailboxes.insert(format!("{}@{d}", local.to_ascii_lowercase()));
            }
        }
        Some(Expected {
            databases,
            mailboxes,
        })
    }

    fn backups(&self) -> Result<BTreeMap<String, (u64, i64)>, DaError> {
        match self.get("CMD_API_FILE_MANAGER", &[("path", "/backups")]) {
            Ok(text) => Ok(backups_in(&text)),
            // No `backups` folder yet.
            Err(DaError::Api(_)) => Ok(BTreeMap::new()),
            Err(e) => Err(e),
        }
    }

    /// Asks for a site backup with every part. DirectAdmin's versions take the form with and
    /// without `form_version`; the second is tried when the first is refused.
    fn make_backup(&self, domain: &str) -> Result<(), DaError> {
        let selects: Vec<(String, &str)> = BACKUP_PARTS
            .iter()
            .enumerate()
            .map(|(i, p)| (format!("select{i}"), *p))
            .collect();
        let mut last = None;
        for with_version in [true, false] {
            let mut params: Vec<(&str, &str)> = vec![("action", "backup"), ("domain", domain)];
            if with_version {
                params.push(("form_version", "4"));
            }
            params.extend(selects.iter().map(|(k, v)| (k.as_str(), *v)));
            match self.post("CMD_API_SITE_BACKUP", &params) {
                Ok(_) => return Ok(()),
                Err(DaError::Api(m)) => last = Some(DaError::Api(m)),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| DaError::Api("the backup was refused".to_owned())))
    }

    /// Streams `~/backups/<name>` to `dest`: `CMD_FILE_MANAGER?path=` (what DirectAdmin's
    /// documentation names), or the path after `CMD_FILE_MANAGER/` when that is refused.
    fn download(&self, name: &str, dest: &Path, max: u64) -> Result<u64, DaError> {
        let path = format!("/backups/{name}");
        match self.download_from(
            &format!("{}/CMD_FILE_MANAGER", self.base),
            Some(&path),
            dest,
            max,
        ) {
            Err(DaError::Api(_)) => self.download_from(
                &format!("{}/CMD_FILE_MANAGER{path}", self.base),
                None,
                dest,
                max,
            ),
            other => other,
        }
    }

    fn download_from(
        &self,
        url: &str,
        path: Option<&str>,
        dest: &Path,
        max: u64,
    ) -> Result<u64, DaError> {
        let mut req = self
            .agent
            .get(url)
            .header("Authorization", self.auth.expose_secret());
        if let Some(p) = path {
            req = req.query("path", p);
        }
        let mut resp = req
            .config()
            .timeout_global(None)
            .timeout_recv_body(Some(REQUEST_TIMEOUT))
            .build()
            .call()
            .map_err(transport)?;
        if resp.status() == 401 || resp.status() == 403 {
            return Err(DaError::Login);
        }
        if resp.status() != 200 {
            return Err(DaError::Api(format!(
                "the download answered {}",
                resp.status()
            )));
        }
        let mut reader = resp
            .body_mut()
            .with_config()
            .limit(max.saturating_add(1))
            .reader();
        let mut out = File::create(dest).map_err(|e| DaError::Local(e.to_string()))?;
        let mut buf = vec![0_u8; 256 * 1024];
        let mut saved = 0_u64;
        let mut head: Vec<u8> = Vec::with_capacity(512);
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| DaError::Connect(e.to_string()))?;
            if n == 0 {
                break;
            }
            if head.len() < 512 {
                let take = (512 - head.len()).min(n);
                head.extend_from_slice(&buf[..take]);
            }
            saved += n as u64;
            if saved > max {
                return Err(DaError::TooBig(max));
            }
            out.write_all(&buf[..n])
                .map_err(|e| DaError::Local(e.to_string()))?;
        }
        out.flush().map_err(|e| DaError::Local(e.to_string()))?;
        // A page (the login page, an error) instead of the file.
        if !looks_like_archive(&head) {
            return Err(DaError::Api(
                "the download is not a backup archive".to_owned(),
            ));
        }
        Ok(saved)
    }

    fn remove(&self, name: &str) -> Result<(), DaError> {
        let path = format!("/backups/{name}");
        self.post(
            "CMD_API_FILE_MANAGER",
            &[
                ("action", "multiple"),
                ("button", "delete"),
                ("path", "/backups"),
                ("select0", &path),
            ],
        )
        .map(|_| ())
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, DaError> + Send + 'static,
) -> Result<T, DaError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| DaError::Local(e.to_string()))?
}

fn da_error(e: &DaError) -> AppError {
    match e {
        DaError::Login => AppError::conflict("login_refused", e.to_string()),
        DaError::Tls(_) => AppError::conflict("certificate_not_trusted", e.to_string()),
        _ => AppError::conflict("server_unreachable", e.to_string()),
    }
}

/// Start an import with the account's own DirectAdmin login: the login is tried at once (so a
/// wrong one fails here), then the backup is made (or the newest one taken), fetched, converted
/// and imported in the background.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/directadmin/user-import", tag = "migration",
    operation_id = "importDirectadminAccountWithItsLogin", security(("session" = [])),
    request_body = DirectadminUserImport,
    responses(
        (status = 201, description = "The transfer, under way", body = MigrationTransferView),
        (status = 409, description = "`login_refused`, `certificate_not_trusted`, `server_unreachable`, `no_backup` or `import_unavailable`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn start_route(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<DirectadminUserImport>,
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
    let port = req.port.unwrap_or(2222);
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
            "Use the DirectAdmin account's user name.",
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
        .map_or_else(|| tenant_name(&user), str::to_ascii_lowercase);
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
        .map_err(|e| da_error(&DaError::Connect(e.to_string())))?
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
    let session = Session::new(base.clone(), &user, &password, req.insecure_tls);
    let s = session.clone();
    let use_existing = req.use_existing_backup;
    let (domains, existing, expected) = blocking(move || {
        let d = s.domains()?;
        let b = if use_existing {
            s.backups()?
        } else {
            BTreeMap::new()
        };
        let e = s.expected(&d);
        Ok((d, b, e))
    })
    .await
    .map_err(|e| da_error(&e))?;
    let Some(domain) = domains
        .iter()
        .find(|d| builtpanel_domain::Fqdn::parse(d).is_ok())
        .cloned()
    else {
        return Err(da_error(&DaError::Api(
            "the account has no domain that can be used here".to_owned(),
        )));
    };
    if use_existing && existing.is_empty() {
        return Err(AppError::conflict(
            "no_backup",
            "There is no backup in the account's backups folder.",
        ));
    }
    let t = store::insert(
        &state.db,
        &NewTransfer {
            source_type: "directadmin",
            source_host: Some(&host),
            backup_file: &format!("da-fetched-{}.tar", Uuid::new_v4().simple()),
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
    progress(
        &state,
        t.id,
        if use_existing {
            "Downloading the backup"
        } else {
            "DirectAdmin is making the backup"
        },
    )
    .await;
    log(
        &state,
        t.id,
        format!(
            "Admin import started: DirectAdmin account {user} on {host} becomes {here}. Logged in at {base}."
        ),
    )
    .await;
    builtpanel_audit::insert(
        &state.db,
        &audit("migration.directadmin_user_import", &who, t.id),
    )
    .await
    .map_err(internal)?;
    let done = store::get(&state.db, t.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::not_found("transfer"))?;
    if let Some(e) = expected
        && let Ok(mut m) = EXPECTED.lock()
    {
        m.insert(t.id, e);
    }
    let pick = use_existing.then(|| newest(&existing)).flatten();
    tokio::spawn(fetch_then_import(
        state.clone(),
        done.clone(),
        session,
        domain,
        pick,
    ));
    Ok((StatusCode::CREATED, Json(view(done))))
}

/// The newest backup: by its time when the list gives one, else by name.
fn newest(backups: &BTreeMap<String, (u64, i64)>) -> Option<String> {
    backups
        .iter()
        .filter(|(_, (size, _))| *size > 0)
        .max_by(|a, b| (a.1.1, a.0).cmp(&(b.1.1, b.0)))
        .map(|(n, _)| n.clone())
}

async fn fetch_then_import(
    state: MigrationState,
    t: Transfer,
    session: Session,
    domain: String,
    existing: Option<String>,
) {
    match fetch(&state, &t, session, &domain, existing).await {
        Ok(true) => start(state, t),
        Ok(false) => log(&state, t.id, "Cancelled.").await,
        Err(e) => exec::fail_transfer(&state, &t, &e.to_string()).await,
    }
}

async fn fetch(
    state: &MigrationState,
    t: &Transfer,
    session: Session,
    domain: &str,
    existing: Option<String>,
) -> Result<bool, DaError> {
    let made_here = existing.is_none();
    let name = match existing {
        Some(name) => {
            log(
                state,
                t.id,
                format!("Using the backup already there: {name}."),
            )
            .await;
            name
        }
        None => {
            let s = session.clone();
            let before: BTreeSet<String> =
                blocking(move || s.backups()).await?.into_keys().collect();
            let (s, d) = (session.clone(), domain.to_owned());
            blocking(move || s.make_backup(&d)).await?;
            log(
                state,
                t.id,
                "DirectAdmin is making a backup of the account.",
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
            loop {
                tokio::time::sleep(poll).await;
                if !running(state, t.id).await {
                    return Ok(false);
                }
                if started.elapsed() > BACKUP_WAIT {
                    return Err(DaError::Api(
                        "the backup was not finished in time".to_owned(),
                    ));
                }
                let s = session.clone();
                let now = blocking(move || s.backups()).await?;
                let found = now
                    .iter()
                    .filter(|(n, _)| !before.contains(*n))
                    .max_by(|a, b| a.0.cmp(b.0))
                    .map(|(n, (size, _))| (n.clone(), *size));
                let Some((name, size)) = found else { continue };
                if size > 0 && last.as_ref() == Some(&(name.clone(), size)) {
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
            }
        }
    };
    progress(state, t.id, "Downloading the backup").await;
    log(state, t.id, format!("Downloading {name}.")).await;
    let _ = tokio::fs::create_dir_all(state.spool_dir.join("migration")).await;
    let dest = state.spool_dir.join("migration").join(&t.backup_file);
    let (s, n, d, max) = (
        session.clone(),
        name.clone(),
        dest.clone(),
        state.max_backup_bytes,
    );
    let got = blocking(move || s.download(&n, &d, max)).await;
    // A backup made for this import holds the account's data: it does not stay on the server.
    if made_here {
        let (s, n) = (session.clone(), name.clone());
        match blocking(move || s.remove(&n)).await {
            Ok(()) => {
                log(
                    state,
                    t.id,
                    "The backup was removed from the DirectAdmin server.",
                )
                .await
            }
            Err(e) => {
                log(
                    state,
                    t.id,
                    format!("The backup could not be removed from the DirectAdmin server ({e}); remove backups/{name} by hand."),
                )
                .await;
            }
        }
    }
    match got {
        Ok(bytes) => {
            log(state, t.id, format!("Received {bytes} byte(s).")).await;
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
    fn basic_login_is_encoded() {
        assert_eq!(base64(b"alice:pa:ss"), "YWxpY2U6cGE6c3M=");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
    }

    #[test]
    fn the_backups_folder_listing_is_read() {
        let answer = "%2Fbackups%2Fbackup-Dec-02-2026-1.tar.zst=date%3D1764660000%26size%3D2048%26type%3Dfile&%2Fbackups%2Fold=size%3D1%26type%3Ddirectory&%2Fbackups%2Fbackup-Jan-01-2026-1.tar.gz=date%3D1735700000%26size%3D10%26type%3Dfile&%2Fbackups%2Fnotes.txt=size%3D3%26type%3Dfile";
        let b = backups_in(answer);
        assert_eq!(b.len(), 2);
        assert_eq!(
            b.get("backup-Dec-02-2026-1.tar.zst"),
            Some(&(2048, 1_764_660_000))
        );
        assert_eq!(newest(&b).as_deref(), Some("backup-Dec-02-2026-1.tar.zst"));
    }

    #[test]
    fn a_flat_listing_and_a_listing_named_by_path_are_read_too() {
        let flat = "backups/backup-Dec-02-2026-1.tar.zst=path=backup-Dec-02-2026-1.tar.zst&type=file&size=99&date=1764660000&uid=alice&backups/tmp=path=tmp&type=dir&size=4096";
        let b = backups_in(flat);
        assert_eq!(b.len(), 1, "{b:?}");
        assert_eq!(
            b.get("backup-Dec-02-2026-1.tar.zst"),
            Some(&(99, 1_764_660_000))
        );
        assert!(looks_like_archive(&[0x28, 0xb5, 0x2f, 0xfd, 0]));
        assert!(!looks_like_archive(b"<html><body>login</body></html>"));
    }

    #[test]
    fn what_the_backup_lacks_is_named() {
        let expected = Expected {
            databases: ["alice_wp".to_owned(), "alice_shop".to_owned()].into(),
            mailboxes: ["info@example.com".to_owned()].into(),
        };
        let got = builtpanel_import::directadmin::Converted {
            databases: ["alice_wp".to_owned()].into(),
            mailboxes: ["info@example.com".to_owned()].into(),
            ..Default::default()
        };
        assert_eq!(
            missing(&expected, &got),
            vec!["Warning: DirectAdmin lists database(s) the backup has no dump of: alice_shop."]
        );
    }

    #[test]
    fn account_names_lose_what_is_not_allowed_here() {
        assert_eq!(tenant_name("Alice_01"), "alice01");
    }

    #[test]
    fn errors_never_hold_the_password() {
        assert_eq!(DaError::Login.to_string(), "DirectAdmin refused the login");
    }
}
