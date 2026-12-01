//! Fetching a backup from another server over SSH (T15.05).
//!
//! The credential (a password, or a private key and its passphrase) is held in memory only: it
//! is used for one connection and dropped (the `secrecy` types wipe it), it is never written to
//! the database, the log or an error message. The server's host key must be known: the
//! administrator gives its SHA-256 fingerprint, and a connection to a server that shows another
//! key is refused. Without a fingerprint nothing is sent to the server; the error names the
//! fingerprint it showed, so it can be checked and given.
//!
//! The panel connects to the address the name resolves to now (so the name cannot be changed
//! between the check and the connection) and refuses addresses that are not a server on the
//! network: itself, the link-local range of cloud metadata services, and unspecified or multicast
//! ones.

use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use russh::{
    client,
    keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate},
};
use russh_sftp::client::SftpSession;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// How long connecting and logging in may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the connection may be silent while a file comes over.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Bytes read at a time.
const BLOCK: usize = 256 * 1024;

/// How to log in.
pub enum Credential {
    /// A password.
    Password(SecretString),
    /// A private key (OpenSSH or PEM text) and its passphrase, when it has one.
    Key {
        /// The key.
        pem: SecretString,
        /// Its passphrase.
        passphrase: Option<SecretString>,
    },
    /// A private key (OpenSSH text, no passphrase) with an OpenSSH certificate for it.
    Certificate {
        /// The key.
        key: SecretString,
        /// The certificate line (`ssh-ed25519-cert-v01@openssh.com ...`).
        certificate: String,
    },
}

/// Where a backup is and how to reach it.
pub struct Source {
    /// Host name or address.
    pub host: String,
    /// SSH port.
    pub port: u16,
    /// Login name.
    pub user: String,
    /// How to log in.
    pub credential: Credential,
    /// The host key's fingerprint (`SHA256:...`) the server must show.
    pub host_key: Option<String>,
    /// The backup's path on the server.
    pub path: String,
    /// Whether addresses of this machine and its networks are allowed (tests only).
    pub allow_local: bool,
}

/// Why a fetch failed. The messages never contain the credential.
#[derive(Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The address is not one this panel may connect to.
    Refused(String),
    /// The server could not be reached.
    Connect(String),
    /// No fingerprint was given: this is the one the server showed.
    UnknownHostKey(String),
    /// The server showed another key than the one given.
    HostKeyChanged {
        /// What was given.
        expected: String,
        /// What the server showed.
        got: String,
    },
    /// The login was refused.
    Login,
    /// The key could not be read.
    Key(String),
    /// The file could not be read from the server.
    Remote(String),
    /// The file is bigger than the limit.
    TooBig(u64),
    /// The file could not be written here.
    Local(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(m) => write!(f, "this address cannot be used: {m}"),
            Self::Connect(m) => write!(f, "the server could not be reached: {m}"),
            Self::UnknownHostKey(got) => write!(
                f,
                "the server's host key is {got}. If it is the right server, start the transfer again with host_key_sha256 set to it"
            ),
            Self::HostKeyChanged { expected, got } => write!(
                f,
                "the server shows the host key {got}, not {expected}: the connection was refused"
            ),
            Self::Login => write!(f, "the server refused the login"),
            Self::Key(m) => write!(f, "the private key cannot be used: {m}"),
            Self::Remote(m) => write!(f, "the backup could not be read from the server: {m}"),
            Self::TooBig(n) => write!(f, "the backup is {n} bytes, more than is allowed"),
            Self::Local(m) => write!(f, "the backup could not be saved: {m}"),
        }
    }
}

/// What a fetch brought.
#[derive(Debug, PartialEq, Eq)]
pub struct Fetched {
    /// Bytes saved.
    pub bytes: u64,
    /// The server's host key fingerprint.
    pub host_key: String,
}

/// Whether the panel may connect to an address.
#[must_use]
pub fn allowed(ip: IpAddr, allow_local: bool) -> bool {
    if allow_local {
        return !ip.is_unspecified() && !ip.is_multicast();
    }
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_link_local()
                || v4.is_broadcast())
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => allowed(IpAddr::V4(v4), false),
            None => {
                !(v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (v6.segments()[0] & 0xffc0) == 0xfe80)
            }
        },
    }
}

/// Checks the server's host key (opaque: it is only the type of an open session).
pub struct Check {
    expected: Option<String>,
    seen: Arc<Mutex<Option<String>>>,
}

impl client::Handler for Check {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.fingerprint(HashAlg::Sha256),
            PublicKeyOrCertificate::Certificate(cert) => {
                cert.signature_key().fingerprint(HashAlg::Sha256)
            }
        }
        .to_string();
        if let Ok(mut seen) = self.seen.lock() {
            *seen = Some(fingerprint.clone());
        }
        // Without the fingerprint to compare with, nothing may be sent to the server.
        Ok(self.expected.as_deref() == Some(fingerprint.as_str()))
    }
}

/// Connects, checks the host key against `host_key` and logs in. Returns the session and the key
/// fingerprint the server showed.
async fn open(
    host: &str,
    port: u16,
    user: &str,
    credential: Credential,
    host_key: Option<String>,
    allow_local: bool,
) -> Result<(client::Handle<Check>, String), FetchError> {
    let expected = host_key.map(|k| k.trim().to_owned());
    let found = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| FetchError::Connect(e.to_string()))?
        .collect::<Vec<SocketAddr>>();
    let addr = found
        .iter()
        .find(|a| allowed(a.ip(), allow_local))
        .copied()
        .ok_or_else(|| {
            FetchError::Refused(if found.is_empty() {
                "the name does not resolve".to_owned()
            } else {
                "it is this machine, a link-local address or not a server address".to_owned()
            })
        })?;
    let seen = Arc::new(Mutex::new(None));
    let config = client::Config {
        inactivity_timeout: Some(IDLE_TIMEOUT),
        ..client::Config::default()
    };
    let handler = Check {
        expected: expected.clone(),
        seen: seen.clone(),
    };
    let shown = || seen.lock().ok().and_then(|s| s.clone());
    let mut session = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        client::connect(Arc::new(config), addr, handler),
    )
    .await
    {
        Ok(Ok(session)) => session,
        Ok(Err(e)) => {
            return Err(match (shown(), &expected) {
                (Some(got), None) => FetchError::UnknownHostKey(got),
                (Some(got), Some(want)) if &got != want => FetchError::HostKeyChanged {
                    expected: want.clone(),
                    got,
                },
                _ => FetchError::Connect(e.to_string()),
            });
        }
        Err(_) => return Err(FetchError::Connect("timed out".to_owned())),
    };
    let host_key = shown().unwrap_or_default();
    let login = match credential {
        Credential::Password(password) => session
            .authenticate_password(user, password.expose_secret())
            .await
            .map_err(|e| FetchError::Connect(e.to_string()))?,
        Credential::Key { pem, passphrase } => {
            let key = russh::keys::decode_secret_key(
                pem.expose_secret(),
                passphrase.as_ref().map(|p| p.expose_secret()),
            )
            .map_err(|e| FetchError::Key(e.to_string()))?;
            let hash = session
                .best_supported_rsa_hash()
                .await
                .map_err(|e| FetchError::Connect(e.to_string()))?
                .flatten();
            session
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await
                .map_err(|e| FetchError::Connect(e.to_string()))?
        }
        Credential::Certificate { key, certificate } => {
            let key = russh::keys::decode_secret_key(key.expose_secret(), None)
                .map_err(|e| FetchError::Key(e.to_string()))?;
            let certificate = russh::keys::Certificate::from_openssh(certificate.trim())
                .map_err(|e| FetchError::Key(e.to_string()))?;
            session
                .authenticate_openssh_cert(user, Arc::new(key), certificate)
                .await
                .map_err(|e| FetchError::Connect(e.to_string()))?
        }
    };
    if !login.success() {
        return Err(FetchError::Login);
    }
    Ok((session, host_key))
}

/// The host key fingerprint (`SHA256:...`) a server shows, without sending it anything: the connection is
/// refused at the key exchange, before any login.
///
/// # Errors
/// [`FetchError::Refused`] for an address the panel may not connect to, [`FetchError::Connect`] when the
/// server cannot be reached.
pub async fn probe_host_key(
    host: &str,
    port: u16,
    allow_local: bool,
) -> Result<String, FetchError> {
    match open(
        host,
        port,
        "probe",
        Credential::Password(SecretString::from(String::new())),
        None,
        allow_local,
    )
    .await
    {
        Err(FetchError::UnknownHostKey(got)) => Ok(got),
        Err(e) => Err(e),
        Ok(_) => Err(FetchError::Connect(
            "the server did not show its key".to_owned(),
        )),
    }
}

/// An interactive shell on another server: a login, a terminal of a given size, and the bytes both ways.
pub struct Shell {
    session: client::Handle<Check>,
    channel: russh::Channel<client::Msg>,
    /// The host key fingerprint the server showed (`SHA256:...`).
    pub host_key: String,
}

/// What a shell says.
#[derive(Debug, PartialEq, Eq)]
pub enum ShellEvent {
    /// Output (standard output and error come together on a terminal).
    Data(Vec<u8>),
    /// The shell ended (its exit status, when the server sent one).
    Ended(Option<u32>),
}

impl Shell {
    /// Logs in (the host key must match `source.host_key`) and starts a shell on a terminal of
    /// `cols` x `rows` characters. `source.path` is not used.
    ///
    /// # Errors
    /// [`FetchError`]; its text never contains the credential.
    pub async fn open(source: Source, cols: u32, rows: u32) -> Result<Self, FetchError> {
        let Source {
            host,
            port,
            user,
            credential,
            host_key,
            allow_local,
            ..
        } = source;
        let (session, host_key) =
            open(&host, port, &user, credential, host_key, allow_local).await?;
        let remote = |e: &dyn std::fmt::Display| FetchError::Remote(e.to_string());
        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| remote(&e))?;
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await
            .map_err(|e| remote(&e))?;
        channel.request_shell(true).await.map_err(|e| remote(&e))?;
        Ok(Self {
            session,
            channel,
            host_key,
        })
    }

    /// Sends keystrokes.
    ///
    /// # Errors
    /// [`FetchError::Remote`] when the connection is gone.
    pub async fn write(&self, data: &[u8]) -> Result<(), FetchError> {
        self.channel
            .data(data)
            .await
            .map_err(|e| FetchError::Remote(e.to_string()))
    }

    /// Tells the server the terminal changed size.
    ///
    /// # Errors
    /// [`FetchError::Remote`] when the connection is gone.
    pub async fn resize(&self, cols: u32, rows: u32) -> Result<(), FetchError> {
        self.channel
            .window_change(cols, rows, 0, 0)
            .await
            .map_err(|e| FetchError::Remote(e.to_string()))
    }

    /// The next thing the shell says; waits for it. Safe to drop and call again.
    pub async fn next(&mut self) -> ShellEvent {
        let mut status = None;
        loop {
            match self.channel.wait().await {
                Some(
                    russh::ChannelMsg::Data { data } | russh::ChannelMsg::ExtendedData { data, .. },
                ) => {
                    return ShellEvent::Data(data.to_vec());
                }
                Some(russh::ChannelMsg::ExitStatus { exit_status }) => status = Some(exit_status),
                Some(_) => {}
                None => return ShellEvent::Ended(status),
            }
        }
    }

    /// Ends the session.
    pub async fn close(self) {
        let _ = self.channel.close().await;
        let _ = self
            .session
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}

/// What a command ended with.
#[derive(Debug, PartialEq, Eq)]
pub struct Ran {
    /// Its exit status (`None` when the server sent none).
    pub status: Option<u32>,
}

/// Runs one command on the server and hands every line of its output (stdout and stderr together) to
/// `on_line`, as it arrives. Only the output reaches `on_line`: the command text is never reported.
///
/// # Errors
/// [`FetchError`] (the login or the host key), or [`FetchError::Remote`] when the command cannot be
/// started or the server goes silent for too long.
pub async fn run(
    source: Source,
    command: &str,
    mut on_line: impl FnMut(&str) + Send,
) -> Result<Ran, FetchError> {
    let Source {
        host,
        port,
        user,
        credential,
        host_key,
        allow_local,
        ..
    } = source;
    let (session, _) = open(&host, port, &user, credential, host_key, allow_local).await?;
    let remote = |e: &dyn std::fmt::Display| FetchError::Remote(e.to_string());
    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|e| remote(&e))?;
    channel.exec(true, command).await.map_err(|e| remote(&e))?;
    let mut pending = Vec::<u8>::new();
    let mut status = None;
    let flush = |pending: &mut Vec<u8>, on_line: &mut dyn FnMut(&str), all: bool| {
        while let Some(at) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=at).collect();
            on_line(String::from_utf8_lossy(&line[..line.len() - 1]).trim_end_matches('\r'));
        }
        if all && !pending.is_empty() {
            let line = std::mem::take(pending);
            on_line(&String::from_utf8_lossy(&line));
        }
    };
    while let Some(msg) = channel.wait().await {
        match msg {
            russh::ChannelMsg::Data { data } => {
                pending.extend_from_slice(&data);
                flush(&mut pending, &mut on_line, false);
            }
            russh::ChannelMsg::ExtendedData { data, .. } => {
                pending.extend_from_slice(&data);
                flush(&mut pending, &mut on_line, false);
            }
            russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
            _ => {}
        }
    }
    flush(&mut pending, &mut on_line, true);
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    Ok(Ran { status })
}

/// Copies the file at `source.path` to `dest`. `progress` is told how many bytes are saved,
/// now and then.
///
/// # Errors
/// [`FetchError`]. A file that was begun is removed when the fetch fails.
pub async fn fetch(
    source: Source,
    dest: &Path,
    max_bytes: u64,
    mut progress: impl FnMut(u64) + Send,
) -> Result<Fetched, FetchError> {
    let Source {
        host,
        port,
        user,
        credential,
        host_key,
        path,
        allow_local,
    } = source;
    let (session, host_key) = open(&host, port, &user, credential, host_key, allow_local).await?;
    let remote = |e: &dyn std::fmt::Display| FetchError::Remote(e.to_string());
    let channel = session
        .channel_open_session()
        .await
        .map_err(|e| remote(&e))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| remote(&e))?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| remote(&e))?;
    let size = sftp
        .metadata(path.clone())
        .await
        .map_err(|e| remote(&e))?
        .size
        .unwrap_or(0);
    if size > max_bytes {
        return Err(FetchError::TooBig(size));
    }
    let mut from = sftp.open(path).await.map_err(|e| remote(&e))?;
    let mut to = tokio::fs::File::create(dest)
        .await
        .map_err(|e| FetchError::Local(e.to_string()))?;
    let result = async {
        let mut saved = 0u64;
        let mut buf = vec![0u8; BLOCK];
        let mut last = 0u64;
        loop {
            let n = from.read(&mut buf).await.map_err(|e| remote(&e))?;
            if n == 0 {
                break;
            }
            saved += n as u64;
            if saved > max_bytes {
                return Err(FetchError::TooBig(saved));
            }
            to.write_all(&buf[..n])
                .await
                .map_err(|e| FetchError::Local(e.to_string()))?;
            if saved - last >= 32 * 1024 * 1024 {
                progress(saved);
                last = saved;
            }
        }
        to.flush()
            .await
            .map_err(|e| FetchError::Local(e.to_string()))?;
        Ok(saved)
    }
    .await;
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    match result {
        Ok(bytes) => Ok(Fetched { bytes, host_key }),
        Err(e) => {
            let _ = tokio::fs::remove_file(dest).await;
            Err(e)
        }
    }
}

/// Runs `command` on the server and saves what it writes to standard output in `dest`; every line it
/// writes to standard error goes to `on_line` as it arrives (the command text itself is never
/// reported). `progress` is told how many bytes are saved, now and then. A command that ends with a
/// status other than 0 fails, and so does one whose output passes `max_bytes`.
///
/// # Errors
/// [`FetchError`]. A file that was begun is removed when the run fails.
pub async fn run_to_file(
    source: Source,
    command: &str,
    dest: &Path,
    max_bytes: u64,
    mut progress: impl FnMut(u64) + Send,
    mut on_line: impl FnMut(&str) + Send,
) -> Result<Fetched, FetchError> {
    let Source {
        host,
        port,
        user,
        credential,
        host_key,
        allow_local,
        ..
    } = source;
    let (session, host_key) = open(&host, port, &user, credential, host_key, allow_local).await?;
    let remote = |e: &dyn std::fmt::Display| FetchError::Remote(e.to_string());
    let result = async {
        let mut channel = session
            .channel_open_session()
            .await
            .map_err(|e| remote(&e))?;
        channel.exec(true, command).await.map_err(|e| remote(&e))?;
        let mut to = tokio::fs::File::create(dest)
            .await
            .map_err(|e| FetchError::Local(e.to_string()))?;
        let (mut saved, mut last, mut status) = (0_u64, 0_u64, None);
        let mut pending = Vec::<u8>::new();
        let mut lines = |pending: &mut Vec<u8>, all: bool| {
            while let Some(at) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=at).collect();
                on_line(String::from_utf8_lossy(&line[..line.len() - 1]).trim_end_matches('\r'));
            }
            if all && !pending.is_empty() {
                let line = std::mem::take(pending);
                on_line(&String::from_utf8_lossy(&line));
            }
        };
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => {
                    saved += data.len() as u64;
                    if saved > max_bytes {
                        let _ = channel.close().await;
                        return Err(FetchError::TooBig(saved));
                    }
                    to.write_all(&data)
                        .await
                        .map_err(|e| FetchError::Local(e.to_string()))?;
                    if saved - last >= 64 * 1024 * 1024 {
                        progress(saved);
                        last = saved;
                    }
                }
                russh::ChannelMsg::ExtendedData { data, .. } => {
                    pending.extend_from_slice(&data);
                    if pending.len() > 64 * 1024 {
                        pending.truncate(64 * 1024);
                        pending.push(b'\n');
                    }
                    lines(&mut pending, false);
                }
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                _ => {}
            }
        }
        lines(&mut pending, true);
        to.flush()
            .await
            .map_err(|e| FetchError::Local(e.to_string()))?;
        match status {
            Some(0) => Ok(saved),
            Some(n) => Err(FetchError::Remote(format!(
                "the export ended with status {n}"
            ))),
            None => Err(FetchError::Remote(
                "the connection ended before the export finished".to_owned(),
            )),
        }
    }
    .await;
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    match result {
        Ok(bytes) => Ok(Fetched { bytes, host_key }),
        Err(e) => {
            let _ = tokio::fs::remove_file(dest).await;
            Err(e)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_server_addresses_are_allowed() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(allowed(ip("203.0.113.5"), false));
        assert!(
            allowed(ip("10.1.2.3"), false),
            "a private network is a server network"
        );
        assert!(allowed(ip("2001:db8::1"), false));
        for no in [
            "127.0.0.1",
            "0.0.0.0",
            "169.254.169.254",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            assert!(!allowed(ip(no), false), "{no}");
        }
        assert!(allowed(ip("127.0.0.1"), true), "tests may use this machine");
    }

    #[test]
    fn errors_never_hold_a_credential() {
        let text = FetchError::Login.to_string();
        assert_eq!(text, "the server refused the login");
        let text = FetchError::UnknownHostKey("SHA256:abc".into()).to_string();
        assert!(text.contains("SHA256:abc") && text.contains("host_key_sha256"));
    }
}

// ------------------------------------------------------------------- the panel's SSH user CA

/// The panel's SSH user certificate authority (the terminal's single sign-on): an Ed25519 key kept in
/// one file (mode 0600, the panel's own user), made the first time it is needed. A node's SSH server
/// trusts its public key; for each terminal the panel makes a new key and a certificate for it that
/// is good for two minutes and one user.
pub struct UserCa {
    key: russh::keys::PrivateKey,
}

/// How long a terminal certificate is good for (it is only used to log in).
const CERT_SECONDS: u64 = 120;

/// 32 random bytes from the operating system (two version-4 UUIDs: 244 random bits).
fn random32() -> [u8; 32] {
    let mut out = [0_u8; 32];
    out[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    out[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    out
}

fn fresh_ed25519() -> russh::keys::PrivateKey {
    let seed = random32();
    russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(
        &seed,
    ))
}

impl UserCa {
    /// Reads the CA from `path`, or makes it there.
    ///
    /// # Errors
    /// The file cannot be read, written or understood.
    pub fn load_or_create(path: &std::path::Path) -> std::io::Result<Self> {
        use std::io::Write as _;
        let bad = |e: &dyn std::fmt::Display| std::io::Error::other(e.to_string());
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let key =
                    russh::keys::PrivateKey::from_openssh(text.trim()).map_err(|e| bad(&e))?;
                return Ok(Self { key });
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            Err(_) => {}
        }
        let key = fresh_ed25519();
        let text = key
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .map_err(|e| bad(&e))?;
        let tmp = path.with_extension("new");
        {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
        }
        // Another process may have made one meanwhile: keep the first.
        match std::fs::hard_link(&tmp, path) {
            Ok(()) => {
                let _ = std::fs::remove_file(&tmp);
                Ok(Self { key })
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(&tmp);
                Self::load_or_create(path)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// The CA's public key line (`ssh-ed25519 ... builtpanel-terminal-ca`).
    #[must_use]
    pub fn public_line(&self) -> String {
        let mut public = self.key.public_key().clone();
        public.set_comment("builtpanel-terminal-ca");
        public.to_openssh().unwrap_or_default()
    }

    /// A new key with a certificate that lets it log in as `user` for two minutes; `key_id` names the
    /// session in the server's log.
    ///
    /// # Errors
    /// The certificate cannot be made (a clock before 1970, an unusable name).
    pub fn credential(&self, user: &str, key_id: &str, now: u64) -> Result<Credential, String> {
        use russh::keys::ssh_key::certificate::{Builder, CertType};
        let session = fresh_ed25519();
        let nonce = random32();
        let fail = |e: russh::keys::ssh_key::Error| e.to_string();
        let mut builder = Builder::new(
            nonce.to_vec(),
            session.public_key().key_data().clone(),
            now.saturating_sub(30),
            now + CERT_SECONDS,
        )
        .map_err(fail)?;
        builder
            .cert_type(CertType::User)
            .map_err(fail)?
            .key_id(key_id)
            .map_err(fail)?
            .valid_principal(user)
            .map_err(fail)?
            .extension("permit-pty", "")
            .map_err(fail)?;
        let certificate = builder.sign(&self.key).map_err(fail)?;
        Ok(Credential::Certificate {
            key: SecretString::from(
                session
                    .to_openssh(russh::keys::ssh_key::LineEnding::LF)
                    .map_err(fail)?
                    .to_string(),
            ),
            certificate: certificate.to_openssh().map_err(fail)?,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod ca_tests {
    use super::*;

    #[test]
    fn the_ca_is_made_once_and_signs_short_root_certificates() {
        let dir = std::env::temp_dir().join(format!("bp-ca-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ssh-user-ca");
        let ca = UserCa::load_or_create(&path).unwrap();
        let again = UserCa::load_or_create(&path).unwrap();
        assert_eq!(ca.public_line(), again.public_line());
        assert!(ca.public_line().starts_with("ssh-ed25519 "));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let Credential::Certificate { certificate, .. } = ca
            .credential("root", "builtpanel:admin", 1_800_000_000)
            .unwrap()
        else {
            panic!("not a certificate");
        };
        let cert = russh::keys::Certificate::from_openssh(&certificate).unwrap();
        assert_eq!(cert.valid_principals(), ["root".to_owned()]);
        assert_eq!(cert.valid_before() - cert.valid_after(), CERT_SECONDS + 30);
        assert_eq!(cert.key_id(), "builtpanel:admin");
        assert_eq!(cert.signature_key(), ca.key.public_key().key_data());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
