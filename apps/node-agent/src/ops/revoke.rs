//! Revoking a certificate the web server got from an ACME CA (T05.26).
//!
//! The privileged helper reads the newest certificate the web server keeps for the name, the
//! CA it came from and the web server's account keys there (never the certificate's own key).
//! Here each account key is tried against the CA until one is the account that holds the
//! certificate, and that account revokes it. Then the web server is made to get a new
//! certificate at once, as `renew_certificates` does.

use std::{sync::Arc, time::Duration};

use crate::web::WebContext;
use builtpanel_node_protocol::{AgentError, ErrorCode, Operation, Output, RevocationReason};
use builtpanel_priv_helper::webcerts::{AcmeMaterial, valid_host};
use instant_acme::{Account, Key, RevocationRequest};
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer, pem::PemObject as _,
};

/// The longest the whole exchange with the CA may take.
const TIME_LIMIT: Duration = Duration::from_secs(90);

/// The ACME directory of a CA, from its folder name in the web server's storage. Only CAs the
/// panel sends certificates through are known; anything else is refused.
fn directory_url(issuer: &str) -> Option<&'static str> {
    Some(match issuer {
        "acme-v02.api.letsencrypt.org-directory" => {
            "https://acme-v02.api.letsencrypt.org/directory"
        }
        "acme-staging-v02.api.letsencrypt.org-directory" => {
            "https://acme-staging-v02.api.letsencrypt.org/directory"
        }
        "acme.zerossl.com-v2-dv90" => "https://acme.zerossl.com/v2/DV90",
        _ => return None,
    })
}

/// A DER element: tag, length, content.
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes: Vec<u8> = len
            .to_be_bytes()
            .into_iter()
            .skip_while(|b| *b == 0)
            .collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
    out.extend_from_slice(content);
    out
}

/// An "EC PRIVATE KEY" (SEC 1) as PKCS#8 for the P-256 curve, the only one an ACME account key
/// here may use: `{ 0, { id-ecPublicKey, prime256v1 }, OCTET STRING sec1 }`. A key of another
/// curve is refused when it is read.
fn sec1_p256_to_pkcs8(sec1: &[u8]) -> Vec<u8> {
    const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
    const PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    let algorithm = der(
        0x30,
        &[der(0x06, EC_PUBLIC_KEY), der(0x06, PRIME256V1)].concat(),
    );
    der(
        0x30,
        &[&[0x02, 0x01, 0x00][..], &algorithm, &der(0x04, sec1)].concat(),
    )
}

/// An account key from PEM, as PKCS#8; `None` for one that cannot be an ACME account key here.
fn account_key(pem: &str) -> Option<(Key, PrivatePkcs8KeyDer<'static>)> {
    let pkcs8 = match PrivateKeyDer::from_pem_slice(pem.as_bytes()).ok()? {
        PrivateKeyDer::Pkcs8(k) => k,
        PrivateKeyDer::Sec1(k) => sec1_key(&k),
        _ => return None,
    };
    let key = Key::from_pkcs8_der(pkcs8.clone_key()).ok()?;
    Some((key, pkcs8))
}

fn sec1_key(k: &PrivateSec1KeyDer<'_>) -> PrivatePkcs8KeyDer<'static> {
    PrivatePkcs8KeyDer::from(sec1_p256_to_pkcs8(k.secret_sec1_der()))
}

fn acme_reason(reason: RevocationReason) -> instant_acme::RevocationReason {
    match reason {
        RevocationReason::Unspecified => instant_acme::RevocationReason::Unspecified,
        RevocationReason::KeyCompromise => instant_acme::RevocationReason::KeyCompromise,
        RevocationReason::AffiliationChanged => instant_acme::RevocationReason::AffiliationChanged,
        RevocationReason::Superseded => instant_acme::RevocationReason::Superseded,
        RevocationReason::CessationOfOperation => {
            instant_acme::RevocationReason::CessationOfOperation
        }
    }
}

/// The CA says the certificate is revoked already: what was asked for is true.
fn already_revoked(err: &instant_acme::Error) -> bool {
    matches!(err, instant_acme::Error::Api(p)
        if p.r#type.as_deref() == Some("urn:ietf:params:acme:error:alreadyRevoked"))
}

/// What the CA said, for the operator; never a key.
fn ca_said(err: &instant_acme::Error) -> String {
    match err {
        instant_acme::Error::Api(p) => p
            .detail
            .clone()
            .or_else(|| p.r#type.clone())
            .unwrap_or_else(|| "the CA refused".into()),
        other => other.to_string(),
    }
}

/// `revoke_certificate`: revokes the certificate, then has the web server get a new one at
/// once (as `renew_certificates` does for one name).
///
/// # Errors
/// [`AgentError`]: no certificate, a CA or key this cannot use, or the CA refusing (not
/// retryable); the CA or the helper away (retryable).
pub async fn revoke_certificate(
    context: Arc<WebContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::RevokeCertificate { host, reason } = op else {
        return Err(super::wrong_operation());
    };
    if !valid_host(&host) {
        return Err(AgentError::new(
            ErrorCode::InvalidArguments,
            "not a host name",
        ));
    }
    let material = context.acme_material(&host).await?.ok_or_else(|| {
        AgentError::new(
            ErrorCode::InvalidArguments,
            "the web server has no certificate for this name",
        )
    })?;
    let issuer = material.issuer.clone();
    tokio::time::timeout(TIME_LIMIT, revoke(material, reason))
        .await
        .map_err(|_| {
            AgentError::new(ErrorCode::Timeout, "the CA did not answer in time").retryable()
        })??;
    // Revoked: a new certificate is asked for now. When that cannot start, the web server
    // still gets one when its certificate is found revoked; the answer says so.
    let renewing = matches!(
        crate::web::renew_certificates(
            context,
            Operation::RenewCertificates {
                hosts: vec![host.clone()],
            },
        )
        .await,
        Ok(Output::CertificatesRenewing { renewing, .. }) if !renewing.is_empty()
    );
    Ok(Output::CertificateRevoked {
        host,
        issuer,
        renewing,
    })
}

async fn revoke(material: AcmeMaterial, reason: RevocationReason) -> Result<(), AgentError> {
    let refused = |m: String| AgentError::new(ErrorCode::InvalidArguments, m);
    let Some(directory) = directory_url(&material.issuer) else {
        return Err(refused(format!(
            "certificates from {} cannot be revoked here",
            material.issuer
        )));
    };
    let certificate = CertificateDer::pem_slice_iter(material.certificate_pem.as_bytes())
        .next()
        .and_then(Result::ok)
        .ok_or_else(|| refused("the stored certificate cannot be read".into()))?;
    let keys: Vec<_> = material
        .account_keys_pem
        .iter()
        .filter_map(|pem| account_key(pem))
        .collect();
    if keys.is_empty() {
        return Err(refused(
            "the web server has no account key for this CA that can revoke".into(),
        ));
    }
    let request = RevocationRequest {
        certificate: &certificate,
        reason: Some(acme_reason(reason)),
    };
    let mut last = String::from("no account of the web server holds this certificate");
    for (key, pkcs8) in keys {
        let builder = Account::builder()
            .map_err(|e| AgentError::new(ErrorCode::Internal, format!("no HTTP client: {e}")))?;
        let account = match builder
            .from_key((key, PrivateKeyDer::Pkcs8(pkcs8)), directory.to_owned())
            .await
        {
            Ok((account, _)) => account,
            Err(instant_acme::Error::Api(_)) => continue, // no account for this key there
            Err(e) => {
                return Err(AgentError::new(
                    ErrorCode::Internal,
                    format!("the CA cannot be reached: {e}"),
                )
                .retryable());
            }
        };
        match account.revoke(&request).await {
            Ok(()) => return Ok(()),
            Err(e) if already_revoked(&e) => return Ok(()),
            // Another of the web server's accounts may hold it.
            Err(e @ instant_acme::Error::Api(_)) => last = ca_said(&e),
            Err(e) => {
                return Err(AgentError::new(
                    ErrorCode::Internal,
                    format!("the CA cannot be reached: {e}"),
                )
                .retryable());
            }
        }
    }
    Err(refused(last))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn known_cas_map_to_their_directories() {
        assert_eq!(
            directory_url("acme-v02.api.letsencrypt.org-directory"),
            Some("https://acme-v02.api.letsencrypt.org/directory")
        );
        assert_eq!(
            directory_url("acme.zerossl.com-v2-dv90"),
            Some("https://acme.zerossl.com/v2/DV90")
        );
        assert_eq!(directory_url("local"), None);
        assert_eq!(directory_url("../acme"), None);
    }

    #[test]
    fn der_lengths_use_the_long_form_past_127() {
        assert_eq!(der(0x04, &[1, 2]), vec![0x04, 2, 1, 2]);
        let long = der(0x04, &[0; 200]);
        assert_eq!(&long[..3], &[0x04, 0x81, 200]);
        let longer = der(0x04, &[0; 300]);
        assert_eq!(&longer[..4], &[0x04, 0x82, 0x01, 0x2c]);
    }

    /// The SEC 1 key inside a PKCS#8 one comes back as the same PKCS#8 bytes, and both are
    /// accepted as account keys (from PEM, as the web server stores them).
    #[test]
    fn sec1_keys_are_wrapped_into_the_pkcs8_an_account_key_needs() {
        let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let pkcs8 = pair.serialize_der();
        // 30 81 87 | 02 01 00 | 30 13 <algorithm> | 04 6d <SEC 1 key>
        assert_eq!(&pkcs8[27..29], &[0x04, 0x6d]);
        let sec1 = &pkcs8[29..];
        assert_eq!(sec1[0], 0x30, "an ECPrivateKey sequence");
        assert_eq!(sec1_p256_to_pkcs8(sec1), pkcs8);

        let pem = format!(
            "-----BEGIN EC PRIVATE KEY-----\n{}\n-----END EC PRIVATE KEY-----\n",
            base64_lines(sec1)
        );
        assert!(account_key(&pem).is_some());
        assert!(account_key(&pair.serialize_pem()).is_some());
        assert!(account_key("not a key").is_none());
    }

    fn base64_lines(bytes: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }
}
