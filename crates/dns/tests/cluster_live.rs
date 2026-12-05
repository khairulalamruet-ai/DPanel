//! The DNS cluster (T21.06) against real PostgreSQL and two real PowerDNS servers.
//! Ignored by default. Set DATABASE_URL (superuser) and, for each server, its API address, key
//! and DNS address over TCP (host:port): BUILTPANEL_TEST_PDNS_URL, BUILTPANEL_TEST_PDNS_KEY,
//! BUILTPANEL_TEST_PDNS_DNS and BUILTPANEL_TEST_PDNS2_URL, BUILTPANEL_TEST_PDNS2_KEY,
//! BUILTPANEL_TEST_PDNS2_DNS; then run with `--include-ignored`. Skips without them.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use builtpanel_auth_core::secretbox::MasterKey;
use builtpanel_database::{dns as store, dns_servers};
use builtpanel_dns::{
    DnsProvider as _,
    cluster::{ClusterSync, PowerDnsFactory},
    powerdns::{Config, PowerDns},
};
use builtpanel_domain::DnsRecord;
use secrecy::SecretString;
use sqlx::{PgPool, types::Uuid};

const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";

struct Pdns {
    url: String,
    key: String,
    dns: String,
}

fn pdns(prefix: &str) -> Option<Pdns> {
    Some(Pdns {
        url: std::env::var(format!("{prefix}_URL")).ok()?,
        key: std::env::var(format!("{prefix}_KEY")).ok()?,
        dns: std::env::var(format!("{prefix}_DNS")).ok()?,
    })
}

/// What the server at `dns` (host:port, over TCP) answers for `name`'s A records.
fn dig(dns: &str, name: &str) -> Vec<String> {
    let (host, port) = dns.rsplit_once(':').unwrap();
    let out = std::process::Command::new("dig")
        .args([
            "+tcp",
            "+norec",
            "+short",
            "-p",
            port,
            &format!("@{host}"),
            name,
            "A",
        ])
        .output()
        .expect("dig runs");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A tenant with a domain and its zone; returns the zone.
async fn zone(pool: &PgPool, name: &str, records: &[DnsRecord]) -> Uuid {
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts (kind, username, email, password_hash)
         VALUES ('client', 'alice', 'alice@example.com', $1) RETURNING id",
    )
    .bind(HASH)
    .fetch_one(pool)
    .await
    .unwrap();
    let node: Uuid = sqlx::query_scalar("INSERT INTO nodes (name) VALUES ('node1') RETURNING id")
        .fetch_one(pool)
        .await
        .unwrap();
    let plan: Uuid = sqlx::query_scalar("SELECT id FROM plans WHERE is_default")
        .fetch_one(pool)
        .await
        .unwrap();
    let tenant: Uuid = sqlx::query_scalar(
        "INSERT INTO tenants (owner_account_id, node_id, plan_id, username, uid)
         VALUES ($1, $2, $3, 'alice', 10000) RETURNING id",
    )
    .bind(account)
    .bind(node)
    .bind(plan)
    .fetch_one(pool)
    .await
    .unwrap();
    let domain: Uuid = sqlx::query_scalar(
        "INSERT INTO domains (tenant_id, fqdn, kind) VALUES ($1, $2, 'addon') RETURNING id",
    )
    .bind(tenant)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    store::create_zone(&mut conn, domain, name, records)
        .await
        .unwrap()
        .id
}

/// Sets a zone's SOA serial through the API, as someone could by hand.
fn set_serial_by_hand(p: &Pdns, zone: &str, serial: u32) {
    let url = format!("{}/api/v1/servers/localhost/zones/{zone}.", p.url);
    let mut got = ureq::get(&url).header("X-API-Key", &p.key).call().unwrap();
    let body: serde_json::Value = got.body_mut().read_json().unwrap();
    let soa = body["rrsets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["type"] == "SOA")
        .unwrap();
    let content = soa["records"][0]["content"].as_str().unwrap();
    let mut fields: Vec<String> = content.split(' ').map(str::to_owned).collect();
    fields[2] = serial.to_string();
    let patch = serde_json::json!({"rrsets": [{
        "name": format!("{zone}."), "type": "SOA", "ttl": soa["ttl"], "changetype": "REPLACE",
        "records": [{"content": fields.join(" "), "disabled": false}],
    }]});
    ureq::patch(&url)
        .header("X-API-Key", &p.key)
        .send_json(&patch)
        .unwrap();
}

async fn add_server(pool: &PgPool, master: &MasterKey, name: &str, p: &Pdns) -> Uuid {
    let id = Uuid::now_v7();
    let sealed = master
        .seal(&dns_servers::key_context(id), p.key.as_bytes())
        .unwrap();
    sqlx::query("INSERT INTO dns_servers (id, name, api_url, api_key_enc) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(name)
        .bind(&p.url)
        .bind(sealed)
        .execute(pool)
        .await
        .unwrap();
    id
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "needs PostgreSQL and two PowerDNS servers (see the file header)"]
async fn every_zone_reaches_both_servers_and_one_that_was_off_catches_up(pool: PgPool) {
    let (Some(one), Some(two)) = (pdns("BUILTPANEL_TEST_PDNS"), pdns("BUILTPANEL_TEST_PDNS2"))
    else {
        eprintln!("skipped: two PowerDNS servers are not configured");
        return;
    };
    let master = MasterKey::from_bytes(&[9u8; 32]);
    let name = format!("cluster-{}.test", std::process::id());
    let www = format!("www.{name}");
    let zone_id = zone(
        &pool,
        &name,
        &[DnsRecord::parse("www", "A", "192.0.2.10", Some(300), None).unwrap()],
    )
    .await;
    let a = add_server(&pool, &master, "one", &one).await;
    add_server(&pool, &master, "two", &two).await;
    sqlx::query("UPDATE dns_cluster SET enabled = true")
        .execute(&pool)
        .await
        .unwrap();
    let sync = ClusterSync::new(
        pool.clone(),
        master.clone(),
        Arc::new(PowerDnsFactory),
        Arc::new(vec![format!("ns1.{name}.")]),
    );

    // The zone reaches both servers, and both answer for it.
    assert_eq!(sync.run_once().await.pushed, 2);
    for p in [&one, &two] {
        assert_eq!(dig(&p.dns, &www), ["192.0.2.10"], "{}", p.dns);
    }

    // One turned off: the other still answers and gets the change; the one off keeps what it had.
    sqlx::query("UPDATE dns_servers SET enabled = false WHERE id = $1")
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE dns_records SET content = '192.0.2.20' WHERE zone_id = $1")
        .bind(zone_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(sync.run_once().await.pushed, 1);
    assert_eq!(dig(&two.dns, &www), ["192.0.2.20"]);
    assert_eq!(dig(&one.dns, &www), ["192.0.2.10"]);

    // On again: it catches up.
    sqlx::query("UPDATE dns_servers SET enabled = true WHERE id = $1")
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(sync.run_once().await.pushed, 1);
    assert_eq!(dig(&one.dns, &www), ["192.0.2.20"]);

    // The health check reads both servers' versions.
    sync.check_health().await;
    let health: Vec<(Option<bool>, Option<String>)> =
        sqlx::query_as("SELECT healthy, version FROM dns_servers ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    for (healthy, version) in &health {
        assert_eq!(*healthy, Some(true));
        assert!(
            version
                .as_deref()
                .unwrap()
                .starts_with("PowerDNS Authoritative "),
            "{version:?}"
        );
    }

    // T21.07: each server's serial is kept after a push; a serial changed by hand on a server
    // differs from it, and a resync to that server makes them agree again.
    let recorded = |server: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT sz.serial FROM dns_server_zones sz JOIN dns_servers s ON s.id = sz.server_id
                 WHERE s.name = $1",
            )
            .bind(server)
            .fetch_one(&pool)
            .await
            .unwrap()
            .unwrap()
        }
    };
    let serial_on = |p: &Pdns| {
        let name = name.clone();
        let p = PowerDns::new(&Config {
            url: p.url.clone(),
            api_key: SecretString::from(p.key.clone()),
            server_id: "localhost".into(),
        });
        async move {
            let all = p.zone_serials().await.unwrap();
            i64::from(all.iter().find(|(n, _)| *n == name).unwrap().1)
        }
    };
    assert_eq!(serial_on(&one).await, recorded("one").await);
    assert_eq!(serial_on(&two).await, recorded("two").await);
    set_serial_by_hand(&two, &name, 1_234_567_890);
    assert_ne!(
        serial_on(&two).await,
        recorded("two").await,
        "the change shows"
    );
    let b: Uuid = sqlx::query_scalar("SELECT id FROM dns_servers WHERE name = 'two'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    dns_servers::mark_behind(&mut conn, Some(b), &[zone_id])
        .await
        .unwrap();
    drop(conn);
    assert_eq!(sync.sync_one(b).await.pushed, 1);
    assert_eq!(serial_on(&two).await, recorded("two").await, "agreed again");

    // A wrong key is refused, and the refusal does not repeat the key.
    let wrong = PowerDns::new(&Config {
        url: one.url.clone(),
        api_key: SecretString::from("wrong-key-0123456789".to_owned()),
        server_id: "localhost".into(),
    });
    let refused = wrong.version().await.unwrap_err().to_string();
    assert!(!refused.contains("wrong-key-0123456789"), "{refused}");
    assert!(!format!("{wrong:?}").contains("wrong-key"));

    for p in [&one, &two] {
        PowerDns::new(&Config {
            url: p.url.clone(),
            api_key: SecretString::from(p.key.clone()),
            server_id: "localhost".into(),
        })
        .delete_zone(&name)
        .await
        .unwrap();
    }
}
