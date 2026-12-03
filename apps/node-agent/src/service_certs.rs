//! The certificates of the node's services (T05.24): the panel's own names, the mail server
//! and the file server (FTPS).
//!
//! An administrator chooses where each one comes from ([`ServiceCertificateSource`]):
//!
//! - **automatic**: the web server gets a certificate for the service's name from its issuer and
//!   renews it (the name is in its `automate` list; for the panel, its own names are served
//!   anyway). The agent reads it from the web server's storage and hands it to the service, and
//!   again whenever it changes ([`keep_in_sync`]).
//! - **custom**: an uploaded certificate and key.
//! - **self-signed**: one made here, once, for the name.
//!
//! The choice is kept in `<state>/service-certs/<service>.json` (mode 0600: it may hold a key),
//! with a fingerprint of what the service was given, so nothing is handed over twice. A
//! service the node does not run yet keeps the choice: the mail server takes it when it is set
//! up, the file server finds the files when it starts.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use builtpanel_domain::Fqdn;
use builtpanel_node_protocol::{
    AgentError, CERTIFICATE_SERVICES, CertificateInfo, DbPassword, ErrorCode, Operation, Output,
    ServiceCertificate, ServiceCertificateSource,
};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use crate::{ops::tenant::TenantContext, web::WebContext};

/// How often the automatic certificates are looked at again (the web server renews a month
/// before the end, so a day late is harmless).
const SYNC_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Why an automatic certificate is not handed over yet.
const NOT_YET: &str = "the web server has no certificate for this name yet";

/// What the agent keeps for one service.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Choice {
    /// Where the certificate comes from (an uploaded key included).
    source: ServiceCertificateSource,
    /// The self-signed certificate made for it, and its key, so it is made once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    made: Option<(String, DbPassword)>,
    /// The fingerprint (SHA-256 of the PEM) of what the service was given from this choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installed: Option<String>,
    /// That certificate (no key), for the report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installed_pem: Option<String>,
    /// Why it is not in place, if it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn invalid(message: impl Into<String>) -> AgentError {
    AgentError::new(ErrorCode::InvalidArguments, message.into())
}

fn file_of(dir: &Path, service: &str) -> PathBuf {
    dir.join(format!("{service}.json"))
}

/// The choice kept for `service`, if any.
pub(crate) fn load(dir: &Path, service: &str) -> Option<Choice> {
    let bytes = std::fs::read(file_of(dir, service)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save(dir: &Path, service: &str, choice: &Choice) -> Result<(), AgentError> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let failed = |e: std::io::Error| {
        AgentError::new(
            ErrorCode::Internal,
            format!("cannot keep the certificate choice: {}", e.kind()),
        )
    };
    std::fs::create_dir_all(dir).map_err(failed)?;
    let tmp = dir.join(format!(".{service}.json.tmp"));
    let bytes = serde_json::to_vec(choice).map_err(|e| failed(std::io::Error::other(e)))?;
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(failed)?;
    std::io::Write::write_all(&mut out, &bytes).map_err(failed)?;
    out.sync_all().map_err(failed)?;
    std::fs::rename(&tmp, file_of(dir, service)).map_err(failed)
}

/// The names the web server should get certificates for on the services' behalf.
pub(crate) fn automatic_hosts(dir: &Path) -> Vec<String> {
    let mut hosts: Vec<String> = ["mail", "ftp"]
        .iter()
        .filter_map(|s| match load(dir, s)?.source {
            ServiceCertificateSource::Automatic { host } => host,
            _ => None,
        })
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

/// The panel's uploaded certificate and key, when one was chosen.
pub(crate) fn panel_certificate(dir: &Path) -> Option<(String, String)> {
    match load(dir, "panel")?.source {
        ServiceCertificateSource::Custom {
            certificate_pem,
            private_key_pem: Some(key),
        } => Some((certificate_pem, key.0)),
        _ => None,
    }
}

fn services_dir_of(context: &TenantContext) -> PathBuf {
    context.vhosts_root.with_file_name("service-certs")
}

/// The certificate and key chosen for `service` that need nothing from the web server (an
/// uploaded or a self-signed one), for a service that is being set up. With an automatic choice
/// there is none here; the choice is then marked as not handed over, so the next round does.
pub(crate) async fn chosen_pair(
    context: &TenantContext,
    service: &str,
) -> Option<(String, String)> {
    let dir = services_dir_of(context);
    let mut choice = load(&dir, service)?;
    let pair = match &choice.source {
        ServiceCertificateSource::Custom {
            certificate_pem,
            private_key_pem: Some(key),
        } => Some((certificate_pem.clone(), key.0.clone())),
        ServiceCertificateSource::SelfSigned { .. } => choice
            .made
            .as_ref()
            .map(|(cert, key)| (cert.clone(), key.0.clone())),
        _ => None,
    };
    match &pair {
        Some((cert, _)) => {
            choice.installed = Some(fingerprint(cert));
            choice.installed_pem = Some(cert.clone());
        }
        None => choice.installed = None,
    }
    let _ = save(&dir, service, &choice);
    pair
}

fn fingerprint(pem: &str) -> String {
    sha2::Sha256::digest(pem.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// A plain lower-case host name.
fn plain_host(host: &str) -> Result<String, AgentError> {
    let fqdn = Fqdn::parse(host).map_err(|e| invalid(e.to_string()))?;
    if fqdn.as_str() != host {
        return Err(invalid("the name is not plain lower-case ASCII"));
    }
    Ok(host.to_owned())
}

/// A self-signed certificate for `host`, ten years long.
fn self_signed(host: &str) -> Result<(String, String), AgentError> {
    let make = || -> Result<(String, String), rcgen::Error> {
        let mut params = rcgen::CertificateParams::new(vec![host.to_owned()])?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, host);
        let at = time::OffsetDateTime::now_utc();
        params.not_before = at - time::Duration::days(1);
        params.not_after = at + time::Duration::days(3650);
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        Ok((cert.pem(), key.serialize_pem()))
    };
    make().map_err(|_| AgentError::new(ErrorCode::Internal, "cannot make a certificate"))
}

/// Checks what was asked for `service` and makes what it needs (a self-signed certificate).
fn checked(
    web: &WebContext,
    service: &str,
    source: ServiceCertificateSource,
) -> Result<Choice, AgentError> {
    let mut made = None;
    let source = match (service, source) {
        ("panel", ServiceCertificateSource::Automatic { .. }) => {
            ServiceCertificateSource::Automatic { host: None }
        }
        ("panel", ServiceCertificateSource::SelfSigned { .. }) => {
            return Err(invalid(
                "the panel's names cannot have a self-signed certificate",
            ));
        }
        (_, ServiceCertificateSource::Automatic { host }) => {
            let host = host.ok_or_else(|| invalid("an automatic certificate needs a name"))?;
            ServiceCertificateSource::Automatic {
                host: Some(plain_host(&host)?),
            }
        }
        (_, ServiceCertificateSource::SelfSigned { host }) => {
            let host = plain_host(&host)?;
            let (cert, key) = self_signed(&host)?;
            made = Some((cert, DbPassword(key)));
            ServiceCertificateSource::SelfSigned { host }
        }
        (
            _,
            ServiceCertificateSource::Custom {
                certificate_pem,
                private_key_pem,
            },
        ) => {
            let key =
                private_key_pem.ok_or_else(|| invalid("a certificate came without its key"))?;
            let names = builtpanel_pki::custom::summarize_pem(&certificate_pem)
                .map(|s| s.names)
                .unwrap_or_default();
            // The panel's: one of its names; a service's: any name the certificate has.
            let host = if service == "panel" {
                web.panel_hosts()
                    .into_iter()
                    .find(|h| crate::web::names_cover(&names, h))
                    .ok_or_else(|| invalid("the certificate covers none of the panel's names"))?
            } else {
                names
                    .iter()
                    .find(|n| !n.starts_with("*."))
                    .cloned()
                    .or_else(|| names.first().map(|n| n.replacen("*.", "x.", 1)))
                    .ok_or_else(|| invalid("the certificate names no host"))?
            };
            // The reason is a fixed word, never the material.
            let ok = builtpanel_pki::custom::check(&certificate_pem, &key.0, &host, now())
                .map_err(|e| invalid(format!("certificate refused: {e}")))?;
            use secrecy::ExposeSecret as _;
            ServiceCertificateSource::Custom {
                certificate_pem: ok.certificate_pem,
                private_key_pem: Some(DbPassword(ok.private_key_pem.expose_secret().to_owned())),
            }
        }
    };
    Ok(Choice {
        source,
        made,
        installed: None,
        installed_pem: None,
        error: None,
    })
}

/// Hands the chosen certificate to the mail or file server, unless it has it already. True when
/// it has it now.
async fn apply(web: &WebContext, service: &str, choice: &mut Choice) -> Result<bool, AgentError> {
    let pair = match &choice.source {
        ServiceCertificateSource::Custom {
            certificate_pem,
            private_key_pem: Some(key),
        } => Some((certificate_pem.clone(), key.0.clone())),
        ServiceCertificateSource::Custom { .. } => None,
        ServiceCertificateSource::SelfSigned { .. } => choice
            .made
            .as_ref()
            .map(|(cert, key)| (cert.clone(), key.0.clone())),
        ServiceCertificateSource::Automatic { host } => match host {
            Some(host) => web
                .stored_certificate(host)
                .await?
                .map(|c| (c.certificate_pem, c.private_key_pem)),
            None => None,
        },
    };
    let Some((cert, key)) = pair else {
        choice.error = Some(NOT_YET.to_owned());
        return Ok(false);
    };
    let print = fingerprint(&cert);
    if choice.installed.as_deref() == Some(print.as_str()) {
        choice.error = None;
        return Ok(true);
    }
    let Some(tenants) = web.tenants() else {
        choice.error = Some("this node does not run the service".to_owned());
        return Ok(false);
    };
    let done = match service {
        "mail" => {
            if !crate::ops::mail::has_server(tenants) {
                // Taken when the mail server is set up (see `chosen_pair`).
                choice.error = Some("the mail server is not set up on this node yet".to_owned());
                return Ok(false);
            }
            crate::ops::mail::install_service_certificate(tenants, &cert, &key).await
        }
        _ => crate::ops::ftp::install_service_certificate(tenants, &cert, &key).await,
    };
    match done {
        Ok(()) => {
            choice.installed = Some(print);
            choice.installed_pem = Some(cert);
            choice.error = None;
            Ok(true)
        }
        Err(e) => {
            choice.error = Some(e.message.clone());
            Err(e)
        }
    }
}

/// `set_service_certificate`.
///
/// # Errors
/// [`AgentError`]: an unknown service, a name or certificate that is refused (not retryable),
/// the web server or the service failing (kept, and tried again by [`keep_in_sync`]).
pub async fn set_service_certificate(
    web: Arc<WebContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::SetServiceCertificate { service, source } = op else {
        return Err(crate::ops::wrong_operation());
    };
    if !CERTIFICATE_SERVICES.contains(&service.as_str()) {
        return Err(invalid("not a service with a certificate"));
    }
    let mut choice = checked(&web, &service, source)?;
    let dir = web.services_dir();
    save(&dir, &service, &choice)?;
    // The panel's certificate and the names the web server gets for the services.
    web.reconcile()
        .await
        .map_err(|e| AgentError::new(ErrorCode::Internal, e).retryable())?;
    let applied = if service == "panel" {
        true
    } else {
        // An automatic one may take the web server a moment; later rounds hand it over if
        // this one does not.
        let mut applied = apply(&web, &service, &mut choice).await;
        for _ in 0..10 {
            if !matches!(applied, Ok(false)) || choice.error.as_deref() != Some(NOT_YET) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            applied = apply(&web, &service, &mut choice).await;
        }
        save(&dir, &service, &choice)?;
        applied?
    };
    Ok(Output::ServiceCertificateSet { service, applied })
}

fn info(host: &str, pem: &str) -> Option<CertificateInfo> {
    let s = builtpanel_pki::custom::summarize_pem(pem)?;
    Some(CertificateInfo {
        host: host.to_owned(),
        issuer: s.issuer,
        not_before: s.not_before,
        not_after: s.not_after,
        key_type: s.key_type,
        names: s.names,
    })
}

/// `report_service_certificates`.
///
/// # Errors
/// None in practice: what cannot be read is reported as missing.
pub async fn report_service_certificates(
    web: Arc<WebContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::ReportServiceCertificates = op else {
        return Err(crate::ops::wrong_operation());
    };
    let dir = web.services_dir();
    let mut items = Vec::new();
    // The panel, when it runs here: what the web server shows for its first name.
    if let Some(first) = web.panel_hosts().first().cloned() {
        let choice = load(&dir, "panel");
        let shown = web.probe_panel().await;
        items.push(ServiceCertificate {
            service: "panel".to_owned(),
            source: choice
                .as_ref()
                .map_or("automatic", |c| c.source.kind())
                .to_owned(),
            host: Some(first.clone()),
            certificate: shown.into_iter().find(|c| c.host == first),
            error: None,
        });
    }
    if let Some(tenants) = web.tenants() {
        for service in ["mail", "ftp"] {
            let choice = load(&dir, service);
            let host = choice.as_ref().and_then(|c| match &c.source {
                ServiceCertificateSource::Automatic { host } => host.clone(),
                ServiceCertificateSource::SelfSigned { host } => Some(host.clone()),
                ServiceCertificateSource::Custom {
                    certificate_pem, ..
                } => builtpanel_pki::custom::summarize_pem(certificate_pem)
                    .and_then(|s| s.names.into_iter().next()),
            });
            // What the service was given; without a choice, the file server's own file.
            let pem = match &choice {
                Some(c) => c.installed_pem.clone(),
                None if service == "ftp" => crate::ops::ftp::current_certificate(tenants),
                None => None,
            };
            let certificate = pem.as_deref().and_then(|p| {
                info(host.as_deref().unwrap_or_default(), p).map(|mut i| {
                    if i.host.is_empty() {
                        i.host = i.names.first().cloned().unwrap_or_default();
                    }
                    i
                })
            });
            items.push(ServiceCertificate {
                service: service.to_owned(),
                source: choice
                    .as_ref()
                    .map_or("self_signed", |c| c.source.kind())
                    .to_owned(),
                host,
                certificate,
                error: choice.and_then(|c| c.error),
            });
        }
    }
    Ok(Output::ServiceCertificates { items })
}

/// Hands every automatic certificate that changed (a renewal) to its service, now and then
/// every [`SYNC_EVERY`].
pub async fn keep_in_sync(web: Arc<WebContext>) {
    tokio::time::sleep(Duration::from_secs(60)).await;
    let mut tick = tokio::time::interval(SYNC_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        sync_once(&web).await;
    }
}

/// One round of [`keep_in_sync`].
pub async fn sync_once(web: &Arc<WebContext>) {
    let dir = web.services_dir();
    for service in ["mail", "ftp"] {
        let Some(mut choice) = load(&dir, service) else {
            continue;
        };
        let before = choice.installed.clone();
        if let Err(e) = apply(web, service, &mut choice).await {
            eprintln!(
                "builtpanel-agent: the {service} certificate could not be handed over: {}",
                e.message
            );
        }
        if choice.installed != before || choice.error.is_some() {
            let _ = save(&dir, service, &choice);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_is_kept_private_and_its_names_reach_the_web_server() {
        let dir = std::env::temp_dir().join(format!("bp-service-certs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(automatic_hosts(&dir).is_empty());
        for (service, host) in [("mail", "mail.example.com"), ("ftp", "mail.example.com")] {
            let choice = Choice {
                source: ServiceCertificateSource::Automatic {
                    host: Some(host.into()),
                },
                made: None,
                installed: None,
                installed_pem: None,
                error: None,
            };
            save(&dir, service, &choice).unwrap();
        }
        assert_eq!(automatic_hosts(&dir), vec!["mail.example.com".to_owned()]);
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(dir.join("mail.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let (cert, key) = self_signed("ftp.example.com").unwrap();
        save(
            &dir,
            "panel",
            &Choice {
                source: ServiceCertificateSource::Custom {
                    certificate_pem: cert.clone(),
                    private_key_pem: Some(DbPassword(key.clone())),
                },
                made: None,
                installed: None,
                installed_pem: None,
                error: None,
            },
        )
        .unwrap();
        assert_eq!(panel_certificate(&dir), Some((cert.clone(), key)));
        let names = builtpanel_pki::custom::summarize_pem(&cert).unwrap().names;
        assert_eq!(names, vec!["ftp.example.com".to_owned()]);
        assert_eq!(fingerprint("a").len(), 64);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
