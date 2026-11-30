//! The sign-in gate of the database studio: the check the node's web server makes before it
//! passes a request on to a tenant's studio (Caddy's forward-auth, see `add_studio_routes`).
//!
//! It listens on the loopback address only (`BUILTPANEL_AGENT_STUDIO_GATE_PORT`, default 18085)
//! and answers one small question per request, from the original address Caddy hands it in
//! `X-Forwarded-Uri`:
//!
//! - `/<tenant>/?bpsignon=<token>`: the one-time link from the panel. The sign-in kept under the
//!   token's SHA-256 is taken (moved away first, so the link works once), checked (its tenant,
//!   its time) and turned into a cookie scoped to `/<tenant>/`: an HMAC-SHA256 of the tenant,
//!   the user and the session's end under a key of the gate's own. The answer is a redirect to
//!   `/<tenant>/` that sets it.
//! - any other request under `/<tenant>/` with a valid cookie for that tenant: 200, with
//!   `X-Tabularis-User` and the tenant's `X-Tabularis-Proxy-Secret`, which the web server puts
//!   on the request it passes on (and drops from what the visitor sent).
//! - anything else: 403, "open the studio again from the panel".
//!
//! It reads nothing but the request's head (16 KiB at most, five seconds at most) and writes one
//! answer, then closes the connection.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use sha2::{Digest as _, Sha256};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};

use crate::ops::tabularis::{self, Signin};

/// The loopback port (`BUILTPANEL_AGENT_STUDIO_GATE_PORT`).
#[must_use]
pub fn port() -> u16 {
    std::env::var("BUILTPANEL_AGENT_STUDIO_GATE_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .filter(|p| *p >= 1024)
        .unwrap_or(18_085)
}

const COOKIE: &str = "bp_studio";
const MAX_HEAD: usize = 16 * 1024;

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// HMAC-SHA256 (RFC 2104).
fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// Equal without telling how much of it was.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The gate's own key, made once (`<state>/studio/gate.key`, readable by the agent only).
fn key(vhosts_root: &Path) -> std::io::Result<Vec<u8>> {
    let file = tabularis::base(vhosts_root).join("gate.key");
    if let Ok(text) = std::fs::read_to_string(&file)
        && text.trim().len() == 64
    {
        return Ok(text.trim().as_bytes().to_vec());
    }
    use std::{io::Read as _, os::unix::fs::OpenOptionsExt as _};
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
    let text = hex(&bytes);
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&file)?;
    std::io::Write::write_all(&mut out, text.as_bytes())?;
    Ok(text.into_bytes())
}

/// The cookie's value: `<user>.<ends>.<mac>` (the tenant is in the MAC and in its path).
fn cookie_value(key: &[u8], tenant: &str, user: &str, ends: i64) -> String {
    let mac = hmac(key, format!("{tenant}\n{user}\n{ends}").as_bytes());
    format!("{user}.{ends}.{}", hex(&mac))
}

/// The user a cookie value names, when it is ours, for this tenant, and not over.
fn check_cookie(key: &[u8], tenant: &str, value: &str) -> Option<String> {
    let (rest, mac) = value.rsplit_once('.')?;
    let (user, ends) = rest.rsplit_once('.')?;
    let ends: i64 = ends.parse().ok()?;
    if ends < now() {
        return None;
    }
    let want = hmac(key, format!("{tenant}\n{user}\n{ends}").as_bytes());
    same(hex(&want).as_bytes(), mac.as_bytes()).then(|| user.to_owned())
}

/// What the gate answers.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    /// Go on, as this user with this secret.
    Allow { user: String, secret: String },
    /// Signed in: set the cookie and go to the studio.
    SignedIn {
        tenant: String,
        cookie: String,
        max_age: i64,
    },
    /// No.
    Deny,
}

/// The tenant and the sign-in token (if any) of the original address.
fn parse_uri(uri: &str) -> Option<(String, Option<String>)> {
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let tenant = path.strip_prefix('/')?.split('/').next()?.to_owned();
    builtpanel_domain::TenantUsername::parse(&tenant).ok()?;
    let token = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("bpsignon="))
        .filter(|t| !t.is_empty() && t.len() <= 128 && t.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_owned);
    Some((tenant, token))
}

/// Decides one request.
fn decide(vhosts_root: &Path, key: &[u8], headers: &BTreeMap<String, String>) -> Answer {
    let Some((tenant, token)) = headers.get("x-forwarded-uri").and_then(|u| parse_uri(u)) else {
        return Answer::Deny;
    };
    let Some(studio) = tabularis::load(vhosts_root, &tenant) else {
        return Answer::Deny;
    };
    if let Some(token) = token {
        let hash = hex(&Sha256::digest(token.as_bytes()));
        let dir = tabularis::sessions_dir(vhosts_root);
        let file = dir.join(&hash);
        let mine = dir.join(format!(".{hash}.taken"));
        // Whoever moves the file away first has the only sign-in it will ever give.
        if std::fs::rename(&file, &mine).is_err() {
            return Answer::Deny;
        }
        let signin = std::fs::read_to_string(&mine)
            .ok()
            .and_then(|t| serde_json::from_str::<Signin>(&t).ok());
        let _ = std::fs::remove_file(&mine);
        return match signin {
            Some(s) if s.tenant == tenant && s.link_expires >= now() && s.session_ends > now() => {
                Answer::SignedIn {
                    cookie: cookie_value(key, &tenant, &s.user, s.session_ends),
                    max_age: s.session_ends - now(),
                    tenant,
                }
            }
            _ => Answer::Deny,
        };
    }
    let cookies = headers
        .get("cookie")
        .map(String::as_str)
        .unwrap_or_default();
    let user = cookies
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .filter(|(name, _)| *name == COOKIE)
        .find_map(|(_, value)| check_cookie(key, &tenant, value));
    match user {
        Some(user) => Answer::Allow {
            user,
            secret: studio.proxy_secret,
        },
        None => Answer::Deny,
    }
}

fn response(answer: &Answer) -> String {
    match answer {
        Answer::Allow { user, secret } => format!(
            "HTTP/1.1 200 OK\r\nX-Tabularis-User: {user}\r\nX-Tabularis-Proxy-Secret: {secret}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
        Answer::SignedIn {
            tenant,
            cookie,
            max_age,
        } => format!(
            "HTTP/1.1 302 Found\r\nLocation: /{tenant}/\r\nSet-Cookie: {COOKIE}={cookie}; Path=/{tenant}/; Max-Age={max_age}; Secure; HttpOnly; SameSite=Lax\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
        Answer::Deny => {
            let body = "<!doctype html><meta charset=utf-8><title>Database studio</title><p>This link does not work any more, or the session has ended. Open the database studio again from the panel.</p>\n";
            format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
    }
}

/// The answer to one request (the raw HTTP response), for the original address and the cookies
/// the browser sent: what the gate would write back to the web server.
///
/// # Errors
/// The gate's key cannot be read or made.
pub fn answer(
    vhosts_root: &Path,
    forwarded_uri: &str,
    cookie: Option<&str>,
) -> std::io::Result<String> {
    let key = key(vhosts_root)?;
    let mut headers = BTreeMap::new();
    headers.insert("x-forwarded-uri".to_owned(), forwarded_uri.to_owned());
    if let Some(c) = cookie {
        headers.insert("cookie".to_owned(), c.to_owned());
    }
    Ok(response(&decide(vhosts_root, &key, &headers)))
}

async fn read_head(stream: &mut TcpStream) -> Option<BTreeMap<String, String>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
    }
    let text = std::str::from_utf8(&buf).ok()?;
    let mut headers = BTreeMap::new();
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Some(headers)
}

async fn serve_one(mut stream: TcpStream, vhosts_root: PathBuf, key: Vec<u8>) {
    let Ok(Some(headers)) =
        tokio::time::timeout(Duration::from_secs(5), read_head(&mut stream)).await
    else {
        return;
    };
    let answer = decide(&vhosts_root, &key, &headers);
    let _ = stream.write_all(response(&answer).as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Serves the gate for as long as the agent runs.
pub async fn serve_forever(vhosts_root: PathBuf) {
    let key = match key(&vhosts_root) {
        Ok(k) => k,
        Err(e) => {
            eprintln!(
                "builtpanel-agent: the studio's gate has no key: {}",
                e.kind()
            );
            return;
        }
    };
    let listener = match TcpListener::bind(("127.0.0.1", port())).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("builtpanel-agent: the studio's gate cannot listen: {e}");
            return;
        }
    };
    loop {
        if let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve_one(stream, vhosts_root.clone(), key.clone()));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn hmac_is_rfc_4231() {
        // RFC 4231, test case 2.
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn a_link_works_once_and_a_cookie_only_for_its_tenant() {
        let dir = std::env::temp_dir().join(format!("bp-gate-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("vhosts");
        std::fs::create_dir_all(tabularis::tenants_dir(&root)).unwrap();
        for t in ["alice", "bob"] {
            std::fs::write(
                tabularis::tenants_dir(&root).join(format!("{t}.json")),
                format!(r#"{{"proxy_secret":"secret-of-{t}","provisioning_token":"x","secret_key":"y"}}"#),
            )
            .unwrap();
        }
        let sessions = tabularis::sessions_dir(&root);
        std::fs::create_dir_all(&sessions).unwrap();
        let token = "abc123";
        let hash = hex(&Sha256::digest(token.as_bytes()));
        let signin = Signin {
            tenant: "alice".into(),
            user: "alice".into(),
            link_expires: now() + 60,
            session_ends: now() + 3600,
        };
        std::fs::write(
            sessions.join(&hash),
            serde_json::to_string(&signin).unwrap(),
        )
        .unwrap();
        let key = b"k".repeat(64);
        let head = |uri: &str, cookie: Option<&str>| {
            let mut h = BTreeMap::new();
            h.insert("x-forwarded-uri".to_owned(), uri.to_owned());
            if let Some(c) = cookie {
                h.insert("cookie".to_owned(), c.to_owned());
            }
            h
        };
        // Someone else's tenant in the address: no (and the link is used up, as by anyone who
        // comes first; made again for the rest of the test).
        assert_eq!(
            decide(&root, &key, &head("/bob/?bpsignon=abc123", None)),
            Answer::Deny
        );
        std::fs::write(
            sessions.join(&hash),
            serde_json::to_string(&signin).unwrap(),
        )
        .unwrap();
        let Answer::SignedIn { tenant, cookie, .. } =
            decide(&root, &key, &head("/alice/?bpsignon=abc123", None))
        else {
            panic!("the link should sign in");
        };
        assert_eq!(tenant, "alice");
        // Once only.
        assert_eq!(
            decide(&root, &key, &head("/alice/?bpsignon=abc123", None)),
            Answer::Deny
        );
        // The cookie lets alice in, with alice's secret, and nobody into bob's studio.
        let with = format!("other=1; {COOKIE}={cookie}");
        assert_eq!(
            decide(&root, &key, &head("/alice/api/v1/session", Some(&with))),
            Answer::Allow {
                user: "alice".into(),
                secret: "secret-of-alice".into()
            }
        );
        assert_eq!(
            decide(&root, &key, &head("/bob/", Some(&with))),
            Answer::Deny
        );
        // A changed cookie, no cookie, a bad address, a tenant without a studio: no.
        let forged = with.replace("alice.", "admin:x.");
        assert_eq!(
            decide(&root, &key, &head("/alice/", Some(&forged))),
            Answer::Deny
        );
        assert_eq!(decide(&root, &key, &head("/alice/", None)), Answer::Deny);
        assert_eq!(
            decide(&root, &key, &head("/../etc/", Some(&with))),
            Answer::Deny
        );
        assert_eq!(
            decide(&root, &key, &head("/carol/", Some(&with))),
            Answer::Deny
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
