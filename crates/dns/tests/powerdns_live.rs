//! The PowerDNS provider against a real PowerDNS (deploy/dev/compose.yml).
//! Ignored by default. Set BUILTPANEL_TEST_PDNS_URL (for example http://127.0.0.1:8053)
//! and BUILTPANEL_TEST_PDNS_KEY, then run with `--include-ignored`; skips without them.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use builtpanel_dns::{
    DnsError, DnsProvider, ZoneSpec,
    powerdns::{Config, PowerDns},
};
use builtpanel_domain::DnsRecord;
use secrecy::SecretString;

fn server() -> Option<PowerDns> {
    let url = std::env::var("BUILTPANEL_TEST_PDNS_URL").ok()?;
    let key = std::env::var("BUILTPANEL_TEST_PDNS_KEY").ok()?;
    Some(PowerDns::new(&Config {
        url,
        api_key: SecretString::from(key),
        server_id: "localhost".into(),
    }))
}

fn rec(name: &str, t: &str, content: &str, ttl: u32, prio: Option<u32>) -> DnsRecord {
    DnsRecord::parse(name, t, content, Some(ttl), prio).unwrap()
}

#[tokio::test]
#[ignore = "needs a PowerDNS (see the file header)"]
async fn zones_and_every_kind_of_record_round_trip_through_a_real_server() {
    let Some(dns) = server() else {
        eprintln!("skipped: no PowerDNS configured");
        return;
    };
    let zone = format!("builtpanel-live-{}.test", std::process::id());
    let spec = ZoneSpec {
        name: zone.clone(),
        nameservers: vec![format!("ns1.{zone}."), format!("ns2.{zone}.")],
    };
    // Not there yet; then created; creating again is fine.
    assert_eq!(dns.list_records(&zone).await.unwrap(), None);
    dns.ensure_zone(&spec).await.unwrap();
    dns.ensure_zone(&spec).await.unwrap();
    assert_eq!(
        dns.list_records(&zone).await.unwrap(),
        Some(vec![]),
        "the server's own SOA and NS are not listed"
    );

    let long_txt = "v=DKIM1; k=rsa; p=".to_owned() + &"A".repeat(500);
    let mut records = vec![
        rec("@", "A", "192.0.2.1", 300, None),
        rec("@", "A", "192.0.2.2", 300, None),
        rec("@", "AAAA", "2001:db8::1", 300, None),
        rec("@", "MX", "mail.example.org.", 300, Some(10)),
        rec("@", "TXT", "v=spf1 a mx ~all", 300, None),
        rec("@", "CAA", "0 issue \"letsencrypt.org\"", 300, None),
        rec("www", "CNAME", "example.org.", 300, None),
        rec("_sip._tcp", "SRV", "5 5060 sip.example.org.", 300, Some(10)),
        rec("sub", "NS", "ns.other.net.", 300, None),
        rec("*.wild", "A", "192.0.2.9", 300, None),
        rec("_domainkey", "TXT", &long_txt, 300, None),
        rec("padded", "TXT", &"0123456789".repeat(60), 300, None),
    ];
    dns.replace_records(&zone, &records).await.unwrap();
    let mut got = dns.list_records(&zone).await.unwrap().unwrap();
    let key = |r: &DnsRecord| (r.name.clone(), r.rtype, r.content.clone());
    records.sort_by_key(key);
    got.sort_by_key(key);
    assert_eq!(got, records, "what was written is what comes back");

    // Replacing with less removes the rest; the server's own records stay.
    let fewer = vec![rec("@", "A", "192.0.2.7", 600, None)];
    dns.replace_records(&zone, &fewer).await.unwrap();
    assert_eq!(dns.list_records(&zone).await.unwrap().unwrap(), fewer);
    dns.replace_records(&zone, &fewer).await.unwrap();
    dns.replace_records(&zone, &[]).await.unwrap();
    assert_eq!(dns.list_records(&zone).await.unwrap().unwrap(), vec![]);

    // The server's refusal is not retryable: a CNAME next to another record.
    let clash = vec![
        rec("x", "A", "192.0.2.1", 300, None),
        rec("x", "CNAME", "a.example.org.", 300, None),
    ];
    let error = dns.replace_records(&zone, &clash).await.unwrap_err();
    assert!(matches!(error, DnsError::Rejected(_)), "{error:?}");
    assert!(!error.is_retryable());

    // The server lists it among its zones (T21.03), without the final dot.
    assert!(dns.list_zones().await.unwrap().contains(&zone));

    // Removing, and removing again.
    dns.delete_zone(&zone).await.unwrap();
    assert!(!dns.list_zones().await.unwrap().contains(&zone));
    dns.delete_zone(&zone).await.unwrap();
    assert_eq!(dns.list_records(&zone).await.unwrap(), None);
    // A zone that is not there cannot take records.
    assert!(matches!(
        dns.replace_records(&zone, &fewer).await.unwrap_err(),
        DnsError::Rejected(_)
    ));
}

#[tokio::test]
#[ignore = "needs a PowerDNS (see the file header)"]
async fn a_wrong_key_is_refused_and_a_dead_address_is_unavailable() {
    let Some(good) = server() else {
        eprintln!("skipped: no PowerDNS configured");
        return;
    };
    let _ = good;
    let url = std::env::var("BUILTPANEL_TEST_PDNS_URL").unwrap();
    let wrong = PowerDns::new(&Config {
        url,
        api_key: SecretString::from("not-the-key".to_owned()),
        server_id: "localhost".into(),
    });
    let error = wrong.list_records("example.com").await.unwrap_err();
    assert!(matches!(error, DnsError::Rejected(_)), "{error:?}");
    let dead = PowerDns::new(&Config {
        url: "http://127.0.0.1:9".into(),
        api_key: SecretString::from("k".to_owned()),
        server_id: "localhost".into(),
    });
    let error = dead.list_records("example.com").await.unwrap_err();
    assert!(error.is_retryable(), "{error:?}");
}

#[tokio::test]
#[ignore = "needs a PowerDNS (see the file header)"]
async fn changing_the_name_servers_updates_the_zone_the_server_already_has() {
    let Some(dns) = server() else {
        eprintln!("skipped: no PowerDNS configured");
        return;
    };
    let zone = format!("builtpanel-ns-{}.test", std::process::id());
    let spec = |ns: &[&str]| ZoneSpec {
        name: zone.clone(),
        nameservers: ns.iter().map(|n| (*n).to_owned()).collect(),
    };
    dns.ensure_zone(&spec(&["ns1.first.net."])).await.unwrap();
    // The apex NS records are the server's own, so they are not in the record list;
    // read them from the server's API directly.
    let apex_ns = || async {
        let url = std::env::var("BUILTPANEL_TEST_PDNS_URL").unwrap();
        let key = std::env::var("BUILTPANEL_TEST_PDNS_KEY").unwrap();
        let zone = zone.clone();
        tokio::task::spawn_blocking(move || {
            let mut r = ureq::get(&format!("{url}/api/v1/servers/localhost/zones/{zone}."))
                .header("X-API-Key", &key)
                .call()
                .unwrap();
            let body: serde_json::Value = r.body_mut().read_json().unwrap();
            let mut ns: Vec<String> = body["rrsets"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| s["type"] == "NS")
                .flat_map(|s| s["records"].as_array().unwrap().clone())
                .map(|r| r["content"].as_str().unwrap().to_owned())
                .collect();
            ns.sort();
            ns
        })
        .await
        .unwrap()
    };
    assert_eq!(apex_ns().await, ["ns1.first.net."]);
    // Same list: nothing changes. A new list: the zone gets it.
    dns.ensure_zone(&spec(&["ns1.first.net."])).await.unwrap();
    dns.ensure_zone(&spec(&["ns1.second.net.", "ns2.second.net."]))
        .await
        .unwrap();
    assert_eq!(apex_ns().await, ["ns1.second.net.", "ns2.second.net."]);
    // No names wanted: the zone's own are left alone.
    dns.ensure_zone(&spec(&[])).await.unwrap();
    assert_eq!(apex_ns().await, ["ns1.second.net.", "ns2.second.net."]);
    dns.delete_zone(&zone).await.unwrap();
}

#[tokio::test]
#[ignore = "needs the machine's DNS and the internet"]
async fn the_system_resolver_finds_the_name_servers_of_a_real_domain() {
    use builtpanel_dns::resolver::{NsResolver, SystemResolver};
    let resolver = SystemResolver::new();
    let found = resolver.lookup_ns("example.com").await.unwrap();
    assert!(!found.is_empty(), "example.com has name servers");
    assert!(
        found
            .iter()
            .all(|n| n.ends_with('.') && n == &n.to_ascii_lowercase()),
        "{found:?}"
    );
    // A name that does not exist has none; that is an answer, not a failure.
    let none = resolver
        .lookup_ns("surely-this-does-not-exist-builtpanel.invalid")
        .await
        .unwrap();
    assert!(none.is_empty(), "{none:?}");
}

#[tokio::test]
#[ignore = "needs a PowerDNS (see the file header)"]
async fn dnssec_keys_are_made_read_switched_and_removed_on_a_real_server() {
    use builtpanel_dns::dnssec::{Algorithm, KeyType, NewKey, key_tag};
    let Some(dns) = server() else {
        eprintln!("skipped: no PowerDNS configured");
        return;
    };
    let zone = format!("builtpanel-sec-{}.test", std::process::id());
    dns.ensure_zone(&ZoneSpec {
        name: zone.clone(),
        nameservers: vec![format!("ns1.{zone}.")],
    })
    .await
    .unwrap();
    dns.replace_records(&zone, &[rec("@", "A", "192.0.2.1", 300, None)])
        .await
        .unwrap();
    assert!(dns.list_keys(&zone).await.unwrap().is_empty());

    let (csk, private) = dns
        .add_key(
            &zone,
            &NewKey {
                key_type: KeyType::Csk,
                algorithm: Algorithm::EcdsaP256Sha256,
                active: true,
                private_key: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (csk.key_type, csk.algorithm, csk.active),
        (KeyType::Csk, Algorithm::EcdsaP256Sha256, true)
    );
    assert_eq!(key_tag(&csk.dnskey), Some(csk.key_tag));
    assert!(!csk.ds.is_empty());
    assert!(
        csk.ds
            .iter()
            .all(|d| d.starts_with(&format!("{} 13 ", csk.key_tag))),
        "the server's DS carries the key tag computed here: {:?}",
        csk.ds
    );
    use secrecy::ExposeSecret as _;
    assert!(
        private.expose_secret().contains("PrivateKey"),
        "the server's private key format"
    );

    // The same private key on a second zone gives the same public key (a cluster copies it).
    let twin = format!("twin-{zone}");
    dns.ensure_zone(&ZoneSpec {
        name: twin.clone(),
        nameservers: vec![format!("ns1.{zone}.")],
    })
    .await
    .unwrap();
    let (copy, _) = dns
        .add_key(
            &twin,
            &NewKey {
                key_type: KeyType::Csk,
                algorithm: Algorithm::EcdsaP256Sha256,
                active: true,
                private_key: Some(private),
            },
        )
        .await
        .unwrap();
    assert_eq!(copy.dnskey, csk.dnskey);

    // A ZSK with RSA, off; then on; then removed.
    let (zsk, _) = dns
        .add_key(
            &zone,
            &NewKey {
                key_type: KeyType::Zsk,
                algorithm: Algorithm::RsaSha256,
                active: false,
                private_key: None,
            },
        )
        .await
        .unwrap();
    assert!(zsk.ds.is_empty() && !zsk.active, "{zsk:?}");
    dns.set_key_active(&zone, zsk.id, true).await.unwrap();
    let keys = dns.list_keys(&zone).await.unwrap();
    assert!(keys.iter().any(|k| k.id == zsk.id && k.active));
    dns.delete_key(&zone, zsk.id).await.unwrap();
    dns.delete_key(&zone, zsk.id).await.unwrap();
    assert_eq!(dns.list_keys(&zone).await.unwrap().len(), 1);

    dns.delete_zone(&twin).await.unwrap();
    // Signed over DNS too, when the test may ask the server (BUILTPANEL_TEST_PDNS_DNS, a TCP
    // address such as 127.0.0.1:5300): `dig` shows the RRSIG at once, the cache was flushed.
    if let Ok(addr) = std::env::var("BUILTPANEL_TEST_PDNS_DNS") {
        let (host, port) = addr.rsplit_once(':').unwrap();
        let out = std::process::Command::new("dig")
            .args([
                "+tcp",
                "+norec",
                "+dnssec",
                "-p",
                port,
                &format!("@{host}"),
                &zone,
                "A",
            ])
            .output()
            .expect("dig runs");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("RRSIG"), "{text}");
    }
    if std::env::var("BUILTPANEL_TEST_PDNS_KEEP").is_err() {
        dns.delete_zone(&zone).await.unwrap();
    } else {
        println!("kept zone {zone}");
    }
}
