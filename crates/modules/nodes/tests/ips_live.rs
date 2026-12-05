//! The IP list (phase 20) over HTTP, against real PostgreSQL and Redis.
//! Ignored by default; run with DATABASE_URL (superuser), REDIS_URL and `--include-ignored`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode, header},
};
use builtpanel_cache::RedisHandle;
use builtpanel_database::{node_ips, rbac::assign_role};
use builtpanel_mod_nodes::{NodesState, router};
use builtpanel_session::{CSRF_HEADER, NewSession, SessionConfig, SessionStore, set_cookie};
use secrecy::SecretString;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";
const IPS: &str = "/api/v1/admin/ips";

struct Env {
    app: Router,
    sessions: SessionStore,
}

struct Browser {
    cookie: String,
    csrf: String,
}

fn env(pool: &PgPool, public_url: Option<&str>, sudo_secs: u64) -> Env {
    let url = std::env::var("REDIS_URL").expect("REDIS_URL must be set");
    let redis = RedisHandle::new(&SecretString::from(url)).expect("valid REDIS_URL");
    let redis_for_limiter = redis.clone();
    let sessions = SessionStore::new(
        redis,
        pool.clone(),
        SessionConfig {
            sudo_window: Duration::from_secs(sudo_secs),
            ..SessionConfig::default()
        },
    );
    let app = router()
        .with_state(NodesState {
            db: pool.clone(),
            sessions: sessions.clone(),
            public_url: public_url.map(Arc::from),
            stream_url: None,
            token_ttl: Duration::from_secs(900),
            ca: None,
            limiter: builtpanel_mod_nodes::enrollment_limiter(redis_for_limiter),
            gateway: None,
            operations: builtpanel_operations::Operations::new(pool.clone()),
            audit: builtpanel_audit::AuditWriter::new(pool.clone()),
            migrate: Default::default(),
        })
        .layer(MockConnectInfo(std::net::SocketAddr::from((
            [198, 51, 100, 7],
            4000,
        ))));
    Env { app, sessions }
}

async fn account(pool: &PgPool, name: &str, roles: &[&str]) -> Uuid {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts (kind, username, email, password_hash)
         VALUES ('admin', $1, $1 || '@example.com', $2) RETURNING id",
    )
    .bind(name)
    .bind(HASH)
    .fetch_one(pool)
    .await
    .unwrap();
    for role in roles {
        assign_role(pool, id, role, None).await.unwrap();
    }
    id
}

impl Env {
    async fn sign_in(&self, account_id: Uuid) -> Browser {
        let (t, data) = self
            .sessions
            .create(NewSession {
                account_id,
                ip: None,
                user_agent: None,
            })
            .await
            .unwrap();
        Browser {
            cookie: set_cookie(&t).split(';').next().unwrap().to_owned(),
            csrf: data.csrf_token.expose().to_owned(),
        }
    }

    /// Returns status, JSON body and the Cache-Control header.
    async fn call(
        &self,
        who: Option<&Browser>,
        method: &str,
        path: &str,
        body: Option<Value>,
        csrf: bool,
    ) -> (StatusCode, Value, Option<String>) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(b) = who {
            req = req.header(header::COOKIE, &b.cookie);
            if csrf {
                req = req.header(CSRF_HEADER, &b.csrf);
            }
        }
        let req = match body {
            Some(v) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => req.body(Body::empty()).unwrap(),
        };
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let cache = res
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            cache,
        )
    }

    async fn send(
        &self,
        who: &Browser,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (s, b, _) = self.call(Some(who), method, path, body, true).await;
        (s, b)
    }
}

fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or_default()
}

async fn audit(pool: &PgPool) -> Vec<(String, Value)> {
    sqlx::query_as("SELECT action, metadata FROM audit_logs ORDER BY at, id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn node(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO nodes (name, status) VALUES ($1, 'online') RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn detected(pool: &PgPool, node_id: Uuid, items: &[(&str, &str, u8)]) {
    let items: Vec<node_ips::Detected<'_>> = items
        .iter()
        .map(|(interface, address, prefix)| node_ips::Detected {
            interface,
            address: address.parse().unwrap(),
            prefix: *prefix,
        })
        .collect();
    let mut conn = pool.acquire().await.unwrap();
    node_ips::record_detected(&mut conn, node_id, &items)
        .await
        .unwrap();
}

/// Plays the node: answers the next `report_addresses` with these addresses.
fn answer_scan(
    pool: PgPool,
    node_id: Uuid,
    items: Vec<(&'static str, &'static str, u8)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let id: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM operations WHERE kind = 'report_addresses' AND status = 'pending' AND node_id = $1",
            )
            .bind(node_id)
            .fetch_optional(&pool)
            .await
            .unwrap();
            if let Some(id) = id {
                detected(&pool, node_id, &items).await;
                sqlx::query(
                    "UPDATE operations SET status = 'dispatched', attempts = 1 WHERE id = $1",
                )
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query("UPDATE operations SET status = 'succeeded', output = '{}', finished_at = now() WHERE id = $1")
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_list_every_nodes_addresses_and_scan_a_node_again(pool: PgPool) {
    let e = env(&pool, None, 600);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let nobody = e.sign_in(account(&pool, "norole", &[]).await).await;
    let a = node(&pool, "alpha").await;
    let b = node(&pool, "beta").await;
    detected(
        &pool,
        a,
        &[("eth0", "203.0.113.7", 24), ("eth0", "2001:db8::7", 64)],
    )
    .await;
    detected(&pool, b, &[("ens3", "198.51.100.20", 26)]).await;

    let (status, body) = e.send(&nobody, "GET", IPS, None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "permission_denied")
    );

    let (status, body) = e.send(&root, "GET", IPS, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["node_name"], "alpha");
    assert_eq!(items[0]["address"], "203.0.113.7");
    assert_eq!(items[0]["family"], 4);
    assert_eq!(items[0]["prefix"], 24);
    assert_eq!(items[0]["is_main"], true);
    assert_eq!(items[1]["address"], "2001:db8::7");
    assert_eq!(items[1]["family"], 6);

    let (_, body) = e
        .send(&root, "GET", &format!("{IPS}?node_id={b}"), None)
        .await;
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    let (_, body) = e.send(&root, "GET", &format!("{IPS}?q=2001"), None).await;
    assert_eq!(body["items"][0]["address"], "2001:db8::7");
    let (_, body) = e.send(&root, "GET", &format!("{IPS}?q=%25"), None).await;
    assert_eq!(
        body["items"].as_array().unwrap().len(),
        0,
        "a % is text, not a pattern"
    );

    // A scan: the node answers with one more address.
    let node_side = answer_scan(
        pool.clone(),
        b,
        vec![("ens3", "198.51.100.20", 26), ("ens3", "198.51.100.21", 26)],
    );
    let (status, body) = e
        .send(
            &root,
            "POST",
            &format!("/api/v1/admin/nodes/{b}/ips/rescan"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    node_side.await.unwrap();
    let got: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["address"].as_str().unwrap())
        .collect();
    assert_eq!(got, ["198.51.100.20", "198.51.100.21"]);

    let (status, _) = e
        .send(
            &root,
            "POST",
            &format!("/api/v1/admin/nodes/{}/ips/rescan", Uuid::now_v7()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = e
        .send(
            &nobody,
            "POST",
            &format!("/api/v1/admin/nodes/{b}/ips/rescan"),
            None,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "permission_denied")
    );
}

/// An account on a node with one domain; returns the domain.
async fn site(pool: &PgPool, node_id: Uuid, name: &str, uid: i32, fqdn: &str) -> Uuid {
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts (kind, username, email, password_hash)
         VALUES ('client', $1, $1 || '@example.com', $2) RETURNING id",
    )
    .bind(format!("{name}owner"))
    .bind(HASH)
    .fetch_one(pool)
    .await
    .unwrap();
    let plan: Uuid = sqlx::query_scalar("SELECT id FROM plans WHERE is_default")
        .fetch_one(pool)
        .await
        .unwrap();
    let tenant: Uuid = sqlx::query_scalar(
        "INSERT INTO tenants (owner_account_id, node_id, plan_id, username, uid)
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(owner)
    .bind(node_id)
    .bind(plan)
    .bind(name)
    .bind(uid)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query_scalar(
        "INSERT INTO domains (tenant_id, fqdn, kind) VALUES ($1, $2, 'primary') RETURNING id",
    )
    .bind(tenant)
    .bind(fqdn)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn ip_id(e: &Env, who: &Browser, address: &str) -> (Uuid, Value) {
    let (_, body) = e
        .send(who, "GET", &format!("{IPS}?q={address}"), None)
        .await;
    let item = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["address"] == address)
        .unwrap_or_else(|| panic!("{address} not listed: {body}"))
        .clone();
    (item["id"].as_str().unwrap().parse().unwrap(), item)
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn an_address_is_changed_made_main_and_removed_only_when_nothing_needs_it(pool: PgPool) {
    let e = env(&pool, None, 600);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    detected(
        &pool,
        a,
        &[
            ("eth0", "203.0.113.7", 24),
            ("eth0", "203.0.113.8", 24),
            ("eth0", "203.0.113.9", 24),
        ],
    )
    .await;
    let d1 = site(&pool, a, "alice", 20001, "alice.com").await;
    site(&pool, a, "bob", 20002, "bob.com").await;
    let (main, item) = ip_id(&e, &root, "203.0.113.7").await;
    assert_eq!(
        (
            item["is_main"].clone(),
            item["domains"].clone(),
            item["accounts"].clone()
        ),
        (json!(true), json!(2), json!(2))
    );
    assert_eq!(item["on_interface"], true);
    let (second, _) = ip_id(&e, &root, "203.0.113.8").await;
    let (third, _) = ip_id(&e, &root, "203.0.113.9").await;

    // A note, a lock and a prefix.
    let (status, body) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{third}"),
            Some(json!({"note": "  spare  ", "locked": true, "prefix": 28})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (
            body["note"].clone(),
            body["locked"].clone(),
            body["prefix"].clone()
        ),
        (json!("spare"), json!(true), json!(28))
    );
    let (status, body) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{third}"),
            Some(json!({"prefix": 33})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{third}"),
            Some(json!({"kind": "other"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // The main address cannot be switched off or dedicated; a locked one cannot become main.
    let (status, body) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{main}"),
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "ip_is_main"));
    let (status, body) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{main}"),
            Some(json!({"kind": "dedicated"})),
        )
        .await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "ip_is_main"));
    let (status, body) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{third}"),
            Some(json!({"main": true})),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "ip_not_usable")
    );

    // A domain chooses the second address: it cannot be switched off, and two accounts on it
    // stop it from being dedicated.
    sqlx::query("UPDATE domains SET ipv4_id = $1 WHERE id = $2")
        .bind(second)
        .bind(d1)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{second}"),
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "ip_in_use"));
    assert!(
        body["detail"].as_str().unwrap().contains("alice.com"),
        "{body}"
    );
    let (status, body) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{second}"),
            Some(json!({"kind": "dedicated"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "one account: {body}");

    // Another main address: the old one stops being it.
    let (status, _) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{third}"),
            Some(json!({"locked": false})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{third}"),
            Some(json!({"main": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["is_main"], true);
    let (_, old) = ip_id(&e, &root, "203.0.113.7").await;
    assert_eq!(old["is_main"], false);

    // Removing: the main one, one in use and one still on the server are refused, and nothing
    // goes when one of them is refused.
    let del = |ids: Vec<Uuid>| json!({ "ids": ids });
    let (status, body) = e.send(&root, "DELETE", IPS, Some(del(vec![third]))).await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "ip_is_main"));
    let (status, body) = e.send(&root, "DELETE", IPS, Some(del(vec![second]))).await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "ip_in_use"));
    let (status, body) = e.send(&root, "DELETE", IPS, Some(del(vec![main]))).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "ip_on_interface")
    );
    // The next scan no longer has the old main address: it can go.
    sqlx::query("UPDATE node_ips SET last_seen_at = now() - interval '1 day' WHERE id = $1")
        .bind(main)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = e
        .send(&root, "DELETE", IPS, Some(del(vec![main, second])))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "ip_in_use"),
        "all or none"
    );
    let (status, body) = e.send(&root, "DELETE", IPS, Some(del(vec![main]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["addresses"], json!(["203.0.113.7"]));
    let (status, _) = e.send(&root, "DELETE", IPS, Some(del(vec![]))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let actions: Vec<String> = audit(&pool).await.into_iter().map(|(a, _)| a).collect();
    assert!(actions.contains(&"networking.ip_updated".to_owned()));
    assert!(actions.contains(&"networking.ip_deleted".to_owned()));
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn removing_addresses_needs_a_recent_password(pool: PgPool) {
    let e = env(&pool, None, 0);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (status, body) = e
        .send(&root, "DELETE", IPS, Some(json!({"ids": [Uuid::now_v7()]})))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "reauth_required")
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn addresses_are_added_by_range_network_and_made_up_ipv6(pool: PgPool) {
    let e = env(&pool, None, 600);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    detected(
        &pool,
        a,
        &[("eth0", "203.0.113.7", 24), ("eth0", "2001:db8::7", 64)],
    )
    .await;
    let url = format!("/api/v1/admin/nodes/{a}/ips");

    let (status, body) = e
        .send(
            &root,
            "POST",
            &url,
            Some(json!({
                "addresses": ["203.0.113.7", "203.0.113.20-203.0.113.21", "198.51.100.0/30"],
                "generate_ipv6": {"network": "2001:db8:5::/64", "count": 2},
                "note": "from the provider",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["skipped"], json!(["203.0.113.7"]));
    let added: Vec<&Value> = body["added"].as_array().unwrap().iter().collect();
    assert_eq!(added.len(), 6, "{body}");
    let find = |a: &str| added.iter().find(|i| i["address"] == a).copied().unwrap();
    assert_eq!(
        (
            find("203.0.113.20")["prefix"].clone(),
            find("203.0.113.20")["interface"].clone()
        ),
        (json!(32), json!("eth0"))
    );
    assert_eq!(find("198.51.100.1")["prefix"], 30);
    assert_eq!(find("198.51.100.2")["origin"], "manual");
    assert_eq!(find("198.51.100.2")["configured"], false);
    assert_eq!(find("198.51.100.2")["note"], "from the provider");
    let v6: Vec<&&Value> = added.iter().filter(|i| i["family"] == 6).collect();
    assert_eq!(v6.len(), 2);
    assert!(
        v6.iter().all(
            |i| i["address"].as_str().unwrap().starts_with("2001:db8:5:0:") && i["prefix"] == 64
        )
    );

    // Bad input, an unknown interface, too many.
    for (body, field) in [
        (json!({"addresses": ["127.0.0.1"]}), "addresses"),
        (
            json!({"addresses": ["203.0.113.40"], "interface": "nosuch0"}),
            "interface",
        ),
        (json!({"addresses": ["10.0.0.0/16"]}), "addresses"),
        (json!({"addresses": []}), "addresses"),
        (
            json!({"addresses": ["203.0.113.40"], "prefix_v4": 40}),
            "prefix_v4",
        ),
        (
            json!({"generate_ipv6": {"network": "2001:db8::/64", "count": 300}}),
            "generate_ipv6",
        ),
    ] {
        let (status, got) = e.send(&root, "POST", &url, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body} -> {got}");
        assert!(got.to_string().contains(field), "{body} -> {got}");
    }
    let (status, _) = e
        .send(
            &root,
            "POST",
            &format!("/api/v1/admin/nodes/{}/ips", Uuid::now_v7()),
            Some(json!({"addresses": ["203.0.113.40"]})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Put on the interface by the panel: listed as configured, and removable while it is there
    // (the panel takes it off again).
    let (status, body) = e
        .send(
            &root,
            "POST",
            &url,
            Some(json!({"addresses": ["203.0.113.40"], "configure": true, "prefix_v4": 24})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["added"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(body["added"][0]["configured"], true);
    let configured = node_ips::configured_of(&pool, a).await.unwrap();
    assert_eq!(configured.len(), 1);
    assert_eq!(
        (
            configured[0].interface.as_str(),
            configured[0].address.as_str(),
            configured[0].prefix
        ),
        ("eth0", "203.0.113.40", 24)
    );
    detected(
        &pool,
        a,
        &[
            ("eth0", "203.0.113.7", 24),
            ("eth0", "2001:db8::7", 64),
            ("eth0", "203.0.113.40", 24),
        ],
    )
    .await;
    let (status, body) = e
        .send(&root, "DELETE", IPS, Some(json!({"ids": [id]})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(node_ips::configured_of(&pool, a).await.unwrap().is_empty());
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn adding_addresses_needs_a_recent_password(pool: PgPool) {
    let e = env(&pool, None, 0);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    let (status, body) = e
        .send(
            &root,
            "POST",
            &format!("/api/v1/admin/nodes/{a}/ips"),
            Some(json!({"addresses": ["203.0.113.40"]})),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "reauth_required")
    );
}

async fn zone(pool: &PgPool, domain: Uuid, name: &str, records: &[(&str, &str, &str)]) -> Uuid {
    let zone: Uuid = sqlx::query_scalar(
        "INSERT INTO dns_zones (domain_id, name, status) VALUES ($1, $2, 'active') RETURNING id",
    )
    .bind(domain)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap();
    for (n, t, c) in records {
        sqlx::query(
            "INSERT INTO dns_records (zone_id, name, rtype, content) VALUES ($1, $2, $3, $4)",
        )
        .bind(zone)
        .bind(n)
        .bind(t)
        .bind(c)
        .execute(pool)
        .await
        .unwrap();
    }
    zone
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_domain_moves_to_another_address_with_its_subdomains_and_zone(pool: PgPool) {
    let e = env(&pool, None, 600);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    let b = node(&pool, "beta").await;
    detected(
        &pool,
        a,
        &[
            ("eth0", "203.0.113.7", 24),
            ("eth0", "203.0.113.8", 24),
            ("eth0", "2001:db8::7", 64),
            ("eth0", "2001:db8::8", 64),
        ],
    )
    .await;
    detected(&pool, b, &[("eth0", "198.51.100.5", 24)]).await;
    let alice = site(&pool, a, "alice", 20001, "alice.com").await;
    let bob = site(&pool, a, "bob", 20002, "bob.com").await;
    let tenant: Uuid = sqlx::query_scalar("SELECT tenant_id FROM domains WHERE id = $1")
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
    let blog: Uuid = sqlx::query_scalar("INSERT INTO domains (tenant_id, fqdn, kind, parent_domain_id) VALUES ($1, 'blog.alice.com', 'sub', $2) RETURNING id")
        .bind(tenant)
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
    let z = zone(
        &pool,
        alice,
        "alice.com",
        &[
            ("@", "A", "203.0.113.7"),
            ("www", "A", "203.0.113.7"),
            ("blog", "A", "203.0.113.7"),
            ("@", "AAAA", "2001:db8::7"),
            ("ext", "A", "192.0.2.50"),
            ("@", "TXT", "203.0.113.7"),
        ],
    )
    .await;
    let (second, _) = ip_id(&e, &root, "203.0.113.8").await;
    let (second6, _) = ip_id(&e, &root, "2001:db8::8").await;
    let (other_node, _) = ip_id(&e, &root, "198.51.100.5").await;

    // The list: every domain on the main addresses.
    let (status, body) = e
        .send(
            &root,
            "GET",
            &format!("/api/v1/admin/domain-ips?node_id={a}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3);
    assert!(
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["ipv4"] == "203.0.113.7" && d["ipv4_id"].is_null())
    );

    // Moving alice.com: its subdomain follows, the records that held the old address change.
    let put = |body: Value| e.send(&root, "PUT", "/api/v1/admin/domain-ips", Some(body));
    let (status, body) = put(
        json!({"domain_ids": [alice], "ipv4": second.to_string(), "ipv6": second6.to_string()}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"][0]["ipv4_before"], "203.0.113.7");
    assert_eq!(body["changed"][0]["ipv4_after"], "203.0.113.8");
    assert_eq!(body["changed"][0]["ipv6_after"], "2001:db8::8");
    let records: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT name, rtype, content FROM dns_records WHERE zone_id = $1 ORDER BY name, rtype",
    )
    .bind(z)
    .fetch_all(&pool)
    .await
    .unwrap();
    for (n, t, c) in &records {
        let want = match (n.as_str(), t.as_str()) {
            ("ext", _) => "192.0.2.50",
            ("@", "TXT") => "203.0.113.7",
            (_, "AAAA") => "2001:db8::8",
            _ => "203.0.113.8",
        };
        assert_eq!(c, want, "{n} {t}");
    }
    let status_now: String = sqlx::query_scalar("SELECT status FROM dns_zones WHERE id = $1")
        .bind(z)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status_now, "pending", "pushed again");
    let (_, body) = e
        .send(&root, "GET", "/api/v1/admin/domain-ips?q=blog", None)
        .await;
    assert_eq!(
        body["items"][0]["ipv4"], "203.0.113.8",
        "the subdomain follows"
    );
    let (_, item) = ip_id(&e, &root, "203.0.113.8").await;
    assert_eq!(
        (item["domains"].clone(), item["accounts"].clone()),
        (json!(2), json!(1))
    );

    // A new subdomain takes its parent's address.
    let news: Uuid = sqlx::query_scalar("INSERT INTO domains (tenant_id, fqdn, kind, parent_domain_id) VALUES ($1, 'shop.alice.com', 'sub', $2) RETURNING id")
        .bind(tenant)
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    builtpanel_database::domain_ips::inherit(&mut conn, news)
        .await
        .unwrap();
    let (v4, _) = builtpanel_database::domain_ips::addresses_of(&mut conn, news)
        .await
        .unwrap();
    assert_eq!(v4, Some("203.0.113.8".parse().unwrap()));

    // Refusals.
    let (status, body) = put(json!({"domain_ids": [blog], "ipv4": "main"})).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a subdomain: {body}"
    );
    let (status, _) = put(json!({"domain_ids": [alice], "ipv4": other_node.to_string()})).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "another node's address"
    );
    let (status, _) = put(json!({"domain_ids": [alice], "ipv4": second6.to_string()})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "the other family");
    let (status, _) = put(json!({"domain_ids": [alice]})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "nothing chosen");
    let (status, _) = put(json!({"domain_ids": [Uuid::now_v7()], "ipv4": "main"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = e
        .send(
            &root,
            "PATCH",
            &format!("{IPS}/{second}"),
            Some(json!({"kind": "dedicated"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = put(json!({"tenant_ids": [sqlx::query_scalar::<_, Uuid>("SELECT tenant_id FROM domains WHERE id = $1").bind(bob).fetch_one(&pool).await.unwrap()], "ipv4": second.to_string()})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "ip_dedicated")
    );
    let (_, body) = e
        .send(&root, "GET", "/api/v1/admin/domain-ips?q=bob", None)
        .await;
    assert_eq!(body["items"][0]["ipv4"], "203.0.113.7", "nothing changed");

    // Back to the main address.
    let (status, body) = put(json!({"tenant_ids": [tenant], "ipv4": "main", "ipv6": "main"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let content: String =
        sqlx::query_scalar("SELECT content FROM dns_records WHERE zone_id = $1 AND name = 'www'")
            .bind(z)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(content, "203.0.113.7");
    let actions: Vec<String> = audit(&pool).await.into_iter().map(|(a, _)| a).collect();
    assert!(actions.contains(&"networking.domain_ip_changed".to_owned()));
}

async fn records_of(pool: &PgPool, zone: Uuid) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT name, rtype, content FROM dns_records WHERE zone_id = $1 ORDER BY name, rtype, content",
    )
    .bind(zone)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn r(n: &str, t: &str, c: &str) -> (String, String, String) {
    (n.to_owned(), t.to_owned(), c.to_owned())
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_server_moves_to_new_addresses_with_its_zones_and_spf(pool: PgPool) {
    let e = env(&pool, None, 600);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    sqlx::query("UPDATE nodes SET public_ip = '203.0.113.7' WHERE id = $1")
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    detected(
        &pool,
        a,
        &[
            ("eth0", "203.0.113.7", 24),
            ("eth0", "203.0.113.8", 24),
            ("eth0", "2001:db8::7", 64),
            // The provider's new address is on the interface already.
            ("eth1", "198.51.100.7", 25),
        ],
    )
    .await;
    let alice = site(&pool, a, "alice", 20001, "alice.com").await;
    let bob = site(&pool, a, "bob", 20002, "bob.com").await;
    let carol = site(&pool, a, "carol", 20003, "carol.com").await;
    let spf = "\"v=spf1 a mx ip4:203.0.113.7 ip4:203.0.113.70 ip4:203.0.113.7/32 ~all\"";
    let za = zone(
        &pool,
        alice,
        "alice.com",
        &[
            ("@", "A", "203.0.113.7"),
            ("www", "A", "203.0.113.7"),
            ("@", "AAAA", "2001:db8::7"),
            ("ext", "A", "192.0.2.50"),
            ("@", "TXT", spf),
            ("note", "TXT", "\"see 203.0.113.7\""),
        ],
    )
    .await;
    let zb = zone(
        &pool,
        bob,
        "bob.com",
        &[
            ("@", "A", "203.0.113.7"),
            // Both addresses at one name: the moved one would repeat the other.
            ("www", "A", "203.0.113.7"),
            ("www", "A", "198.51.100.7"),
        ],
    )
    .await;
    let zc = zone(&pool, carol, "carol.com", &[("@", "A", "203.0.113.8")]).await;
    let body = json!({
        "node_id": a,
        "pairs": [{"from": "203.0.113.7", "to": "198.51.100.7"}],
    });

    // The preview says what will change and changes nothing.
    let (status, preview) = e
        .send(
            &root,
            "POST",
            "/api/v1/admin/ips/migrate/preview",
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["applied"], false);
    let m = &preview["moves"][0];
    assert_eq!(
        (&m["from"], &m["to"], &m["is_main"]),
        (&json!("203.0.113.7"), &json!("198.51.100.7"), &json!(true))
    );
    assert_eq!(
        (&m["to_on_server"], &m["to_listed"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(m["domains"], 3, "every domain is on the main address");
    assert_eq!(m["accounts"], json!(["alice", "bob", "carol"]));
    assert_eq!(m["records"], 4);
    assert_eq!(m["spf_records"], 1);
    assert_eq!(preview["zones"], 2);
    assert_eq!(records_of(&pool, za).await[0], r("@", "A", "203.0.113.7"));
    let (moved, _) = ip_id(&e, &root, "203.0.113.7").await;

    // The migration does the same.
    let (status, done) = e
        .send(
            &root,
            "POST",
            "/api/v1/admin/ips/migrate",
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["applied"], true);
    assert_eq!(done["moves"], preview["moves"], "the preview was the truth");
    assert_eq!(done["zones"], preview["zones"]);
    assert_eq!(
        records_of(&pool, za).await,
        [
            r("@", "A", "198.51.100.7"),
            r("@", "AAAA", "2001:db8::7"),
            r(
                "@",
                "TXT",
                "\"v=spf1 a mx ip4:198.51.100.7 ip4:203.0.113.70 ip4:198.51.100.7/32 ~all\""
            ),
            r("ext", "A", "192.0.2.50"),
            r("note", "TXT", "\"see 203.0.113.7\""),
            r("www", "A", "198.51.100.7"),
        ]
    );
    assert_eq!(
        records_of(&pool, zb).await,
        [r("@", "A", "198.51.100.7"), r("www", "A", "198.51.100.7")]
    );
    assert_eq!(records_of(&pool, zc).await, [r("@", "A", "203.0.113.8")]);
    let statuses: Vec<(String, String)> =
        sqlx::query_as("SELECT name, status FROM dns_zones ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        statuses,
        [
            ("alice.com".to_owned(), "pending".to_owned()),
            ("bob.com".to_owned(), "pending".to_owned()),
            ("carol.com".to_owned(), "active".to_owned()),
        ]
    );
    // The list entry keeps its id and main flag and takes the detected entry's interface.
    let (id, item) = ip_id(&e, &root, "198.51.100.7").await;
    assert_eq!(id, moved);
    assert_eq!(item["is_main"], true);
    assert_eq!(item["interface"], "eth1");
    assert_eq!(item["prefix"], 25);
    let (_, list) = e
        .send(&root, "GET", &format!("{IPS}?node_id={a}"), None)
        .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 3);
    let public: String = sqlx::query_scalar("SELECT host(public_ip) FROM nodes WHERE id = $1")
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(public, "198.51.100.7");
    let log = audit(&pool).await;
    let (action, meta) = log.last().unwrap();
    assert_eq!(action, "networking.ips_migrated");
    assert_eq!(meta["map"], json!([["203.0.113.7", "198.51.100.7"]]));

    // Two addresses swap places.
    let (status, body) = e
        .send(
            &root,
            "POST",
            "/api/v1/admin/ips/migrate",
            Some(json!({"node_id": a, "pairs": [
                {"from": "198.51.100.7", "to": "203.0.113.8"},
                {"from": "203.0.113.8", "to": "198.51.100.7"},
            ]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        records_of(&pool, zb).await,
        [r("@", "A", "203.0.113.8"), r("www", "A", "203.0.113.8")]
    );
    assert_eq!(records_of(&pool, zc).await, [r("@", "A", "198.51.100.7")]);
    let (_, item) = ip_id(&e, &root, "203.0.113.8").await;
    assert_eq!(item["is_main"], true);

    // Refusals: an unlisted address, a new address that serves domains, mixed families, a
    // network of another size.
    let try_ = |pairs: Value| {
        e.send(
            &root,
            "POST",
            "/api/v1/admin/ips/migrate/preview",
            Some(json!({"node_id": a, "pairs": pairs})),
        )
    };
    let (status, body) = try_(json!([{"from": "192.0.2.99", "to": "192.0.2.100"}])).await;
    assert_eq!(
        (status, body["errors"][0]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("unknown_from")),
        "{body}"
    );
    let (status, body) = try_(json!([{"from": "2001:db8::7", "to": "203.0.113.8"}])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = try_(json!([{"from": "203.0.113.0/30", "to": "192.0.2.0/29"}])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = try_(json!([{"from": "198.51.100.7", "to": "203.0.113.8"}])).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "ip_in_use"),
        "{body}"
    );
    // A network moves only the addresses the server lists.
    let (status, body) = try_(json!([{"from": "198.51.100.4/30", "to": "192.0.2.4/30"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["moves"].as_array().unwrap().len(), 1);
    assert_eq!(body["moves"][0]["to"], "192.0.2.7");
    assert_eq!(body["moves"][0]["to_on_server"], false);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn migrating_addresses_needs_a_recent_password(pool: PgPool) {
    let e = env(&pool, None, 0);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    let (status, body) = e
        .send(
            &root,
            "POST",
            "/api/v1/admin/ips/migrate",
            Some(json!({"node_id": a, "pairs": [{"from": "203.0.113.7", "to": "198.51.100.7"}]})),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "reauth_required")
    );
}

/// Plays the node: answers the next pending operation of this kind with an output or an error.
fn answer_op(
    pool: PgPool,
    node_id: Uuid,
    kind: &'static str,
    answer: Result<Value, Value>,
) -> tokio::task::JoinHandle<Value> {
    tokio::spawn(async move {
        loop {
            let row: Option<(Uuid, Value)> = sqlx::query_as(
                "SELECT id, payload FROM operations WHERE kind = $1 AND status = 'pending' AND node_id = $2",
            )
            .bind(kind)
            .bind(node_id)
            .fetch_optional(&pool)
            .await
            .unwrap();
            if let Some((id, payload)) = row {
                sqlx::query(
                    "UPDATE operations SET status = 'dispatched', attempts = 1 WHERE id = $1",
                )
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
                let (status, output, error) = match &answer {
                    Ok(o) => ("succeeded", Some(o.clone()), None),
                    Err(e) => ("failed", None, Some(e.clone())),
                };
                sqlx::query("UPDATE operations SET status = $2, output = $3, error = $4, finished_at = now() WHERE id = $1")
                    .bind(id)
                    .bind(status)
                    .bind(output)
                    .bind(error)
                    .execute(&pool)
                    .await
                    .unwrap();
                return payload;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_servers_resolvers_are_read_and_set_only_when_they_answer(pool: PgPool) {
    use builtpanel_node_protocol::Output;
    let e = env(&pool, None, 600);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    let path = format!("/api/v1/admin/nodes/{a}/resolvers");
    let out = |servers: &[&str], via: &str| {
        serde_json::to_value(Output::Resolvers {
            servers: servers.iter().map(|s| (*s).to_owned()).collect(),
            via: via.to_owned(),
        })
        .unwrap()
    };

    let node_side = answer_op(
        pool.clone(),
        a,
        "read_resolvers",
        Ok(out(&["10.0.0.2"], "systemd-resolved")),
    );
    let (status, body) = e.send(&root, "GET", &path, None).await;
    node_side.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"servers": ["10.0.0.2"], "via": "systemd-resolved"})
    );

    // Checked before anything is sent.
    for bad in [
        json!([]),
        json!(["1.1.1.1", "1.1.1.1"]),
        json!(["dns.google"]),
        json!(["1.1.1.1", "1.0.0.1", "8.8.8.8", "9.9.9.9"]),
    ] {
        let (status, body) = e
            .send(&root, "PUT", &path, Some(json!({"servers": bad})))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let sent: i64 =
        sqlx::query_scalar("SELECT count(*) FROM operations WHERE kind = 'set_resolvers'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sent, 0);

    // One that does not answer: the node refuses and nothing changes.
    let node_side = answer_op(
        pool.clone(),
        a,
        "set_resolvers",
        Err(
            json!({"code": "invalid_arguments", "message": "did not answer: 192.0.2.1", "retryable": false}),
        ),
    );
    let (status, body) = e
        .send(
            &root,
            "PUT",
            &path,
            Some(json!({"servers": ["1.1.1.1", "192.0.2.1"]})),
        )
        .await;
    node_side.await.unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"][0]["code"], "refused_by_node");
    assert!(
        body["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("192.0.2.1")
    );

    let node_side = answer_op(
        pool.clone(),
        a,
        "set_resolvers",
        Ok(out(&["1.1.1.1", "2606:4700:4700::1111"], "resolv.conf")),
    );
    let (status, body) = e
        .send(
            &root,
            "PUT",
            &path,
            Some(json!({"servers": ["1.1.1.1", "2606:4700:4700::1111"]})),
        )
        .await;
    let payload = node_side.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["servers"], json!(["1.1.1.1", "2606:4700:4700::1111"]));
    assert_eq!(
        payload["servers"],
        json!(["1.1.1.1", "2606:4700:4700::1111"])
    );
    let log = audit(&pool).await;
    let (action, meta) = log.last().unwrap();
    assert_eq!(action, "networking.resolvers_set");
    assert_eq!(meta["servers"], json!(["1.1.1.1", "2606:4700:4700::1111"]));
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn setting_resolvers_needs_a_recent_password(pool: PgPool) {
    let e = env(&pool, None, 0);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    let (status, body) = e
        .send(
            &root,
            "PUT",
            &format!("/api/v1/admin/nodes/{a}/resolvers"),
            Some(json!({"servers": ["1.1.1.1"]})),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "reauth_required")
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_new_host_name_is_checked_and_its_mail_server_and_certificates_follow(pool: PgPool) {
    use builtpanel_node_protocol::Output;
    let e = env(&pool, None, 600);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    detected(&pool, a, &[("eth0", "203.0.113.7", 24)]).await;
    sqlx::query("UPDATE nodes SET hostname = 'old.example.com' WHERE id = $1")
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mail_servers (node_id, hostname, applied_hostname) VALUES ($1, 'old.example.com', 'old.example.com')")
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    for (service, source, host) in [
        ("mail", "automatic", "old.example.com"),
        ("ftp", "self_signed", "old.example.com"),
        ("panel", "self_signed", "panel.example.com"),
    ] {
        sqlx::query("INSERT INTO service_certificates (node_id, service, source, host, version, applied_version) VALUES ($1, $2, $3, $4, 1, 1)")
            .bind(a)
            .bind(service)
            .bind(source)
            .bind(host)
            .execute(&pool)
            .await
            .unwrap();
    }
    let path = format!("/api/v1/admin/nodes/{a}/hostname");

    // Not a full name: refused before anything is sent.
    for bad in ["srv", "srv_1.example.com", "203.0.113.7"] {
        let (status, body) = e
            .send(&root, "PUT", &path, Some(json!({"name": bad})))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }

    // The check: a name that does not exist gets a warning, and so does the missing PTR.
    let (status, check) = e
        .send(
            &root,
            "POST",
            &format!("{path}/check"),
            Some(json!({"name": "New.Example.invalid"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{check}");
    assert_eq!(check["name"], "new.example.invalid");
    assert_eq!(check["points_here"], false);
    assert_eq!(check["reverse"][0]["address"], "203.0.113.7");
    assert_eq!(check["reverse"][0]["matches"], false);
    assert_eq!(check["warnings"].as_array().unwrap().len(), 2, "{check}");

    // The node refuses: nothing changes.
    let node_side = answer_op(
        pool.clone(),
        a,
        "set_hostname",
        Err(
            json!({"code": "invalid_arguments", "message": "not a full host name", "retryable": false}),
        ),
    );
    let (status, body) = e
        .send(
            &root,
            "PUT",
            &path,
            Some(json!({"name": "new.example.invalid"})),
        )
        .await;
    node_side.await.unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let name: String = sqlx::query_scalar("SELECT hostname FROM nodes WHERE id = $1")
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "old.example.com");

    // Warnings do not stop the change; the mail server and the certificates for the old name follow.
    let node_side = answer_op(
        pool.clone(),
        a,
        "set_hostname",
        Ok(serde_json::to_value(Output::HostnameSet {
            name: "new.example.invalid".into(),
        })
        .unwrap()),
    );
    let (status, body) = e
        .send(
            &root,
            "PUT",
            &path,
            Some(json!({"name": "new.example.invalid"})),
        )
        .await;
    let payload = node_side.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(payload["name"], "new.example.invalid");
    assert_eq!(body["name"], "new.example.invalid");
    assert_eq!(body["previous"], "old.example.com");
    assert_eq!(body["mail_server_renamed"], true);
    assert_eq!(body["certificates_renamed"], 2);
    assert!(!body["check"]["warnings"].as_array().unwrap().is_empty());
    let name: String = sqlx::query_scalar("SELECT hostname FROM nodes WHERE id = $1")
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "new.example.invalid");
    let mail: (String, String) =
        sqlx::query_as("SELECT hostname, applied_hostname FROM mail_servers WHERE node_id = $1")
            .bind(a)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        mail,
        (
            "new.example.invalid".to_owned(),
            "old.example.com".to_owned()
        ),
        "the mail tick applies it"
    );
    let certs: Vec<(String, String, i32)> = sqlx::query_as("SELECT service, host, version FROM service_certificates WHERE node_id = $1 ORDER BY service")
        .bind(a)
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        certs,
        [
            ("ftp".to_owned(), "new.example.invalid".to_owned(), 2),
            ("mail".to_owned(), "new.example.invalid".to_owned(), 2),
            ("panel".to_owned(), "panel.example.com".to_owned(), 1),
        ]
    );
    let log = audit(&pool).await;
    let (action, meta) = log.last().unwrap();
    assert_eq!(action, "networking.hostname_set");
    assert_eq!(meta["previous"], "old.example.com");

    // Recording it again (the dispatcher does when the node answers) changes nothing more.
    let mut conn = pool.acquire().await.unwrap();
    let again = builtpanel_database::nodes::rename_host(&mut conn, a, "new.example.invalid")
        .await
        .unwrap();
    assert_eq!((again.previous, again.certificates), (None, 0));
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_new_host_name_needs_a_recent_password(pool: PgPool) {
    let e = env(&pool, None, 0);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    let (status, body) = e
        .send(
            &root,
            "PUT",
            &format!("/api/v1/admin/nodes/{a}/hostname"),
            Some(json!({"name": "a.example.com"})),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "reauth_required")
    );
}

async fn set_host(pool: &PgPool, node: Uuid, name: &str) {
    sqlx::query("UPDATE nodes SET hostname = $2 WHERE id = $1")
        .bind(node)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_host_name_in_a_panel_zone_gets_its_records_and_follows_a_new_name(pool: PgPool) {
    let e = env(&pool, None, 600);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let a = node(&pool, "alpha").await;
    detected(
        &pool,
        a,
        &[("eth0", "203.0.113.7", 24), ("eth0", "2001:db8::7", 64)],
    )
    .await;
    let domain = site(&pool, a, "acme", 20_001, "example.invalid").await;
    let z = zone(
        &pool,
        domain,
        "example.invalid",
        &[("srv1", "A", "198.51.100.9"), ("www", "A", "203.0.113.7")],
    )
    .await;
    let path = format!("/api/v1/admin/nodes/{a}/hostname-record");

    // No host name yet: nothing to write.
    let (status, body) = e.send(&root, "POST", &path, Some(json!({}))).await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "no_hostname"));

    // In a panel zone, pointing elsewhere: the state says so.
    set_host(&pool, a, "srv1.example.invalid").await;
    let (status, body) = e.send(&root, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hostname"], "srv1.example.invalid");
    assert_eq!(body["zone"]["name"], "example.invalid");
    assert_eq!(body["zone"]["record_name"], "srv1");
    assert_eq!(body["zone"]["a"], json!(["198.51.100.9"]));
    assert_eq!(body["up_to_date"], false);
    assert_eq!(body["follow"], false);
    assert_eq!(body["points_here"], false);
    assert_eq!(
        body["wanted"],
        json!([
            {"name": "srv1.example.invalid", "type": "A", "content": "203.0.113.7"},
            {"name": "srv1.example.invalid", "type": "AAAA", "content": "2001:db8::7"},
        ])
    );

    // Writing replaces the old address, adds the AAAA and pushes the zone again.
    let (status, body) = e.send(&root, "POST", &path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    assert_eq!(body["record"]["up_to_date"], true);
    assert_eq!(
        records_of(&pool, z).await,
        [
            r("srv1", "A", "203.0.113.7"),
            r("srv1", "AAAA", "2001:db8::7"),
            r("www", "A", "203.0.113.7"),
        ]
    );
    let zone_status: String = sqlx::query_scalar("SELECT status FROM dns_zones WHERE id = $1")
        .bind(z)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        zone_status, "pending",
        "the sync pushes it and the serial goes up"
    );
    let (_, body) = e.send(&root, "POST", &path, Some(json!({}))).await;
    assert_eq!(body["changed"], false, "already right");
    let (action, meta) = audit(&pool).await.pop().unwrap();
    assert_eq!(action, "networking.hostname_record_set");
    assert_eq!(meta["zone"], "example.invalid");

    // Following on: a new name gets the records, the old name loses them.
    let (status, body) = e
        .send(
            &root,
            "POST",
            &path,
            Some(json!({"write": false, "follow": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["follow"], true);
    let mut conn = pool.acquire().await.unwrap();
    let renamed = builtpanel_database::nodes::rename_host(&mut conn, a, "srv2.example.invalid")
        .await
        .unwrap();
    assert_eq!(renamed.host_record.as_deref(), Some("example.invalid"));
    assert_eq!(
        records_of(&pool, z).await,
        [
            r("srv2", "A", "203.0.113.7"),
            r("srv2", "AAAA", "2001:db8::7"),
            r("www", "A", "203.0.113.7"),
        ]
    );

    // Outside every panel zone: nothing is written, the answer says what to make outside.
    let renamed = builtpanel_database::nodes::rename_host(&mut conn, a, "srv.elsewhere.invalid")
        .await
        .unwrap();
    drop(conn);
    assert_eq!(renamed.host_record, None);
    assert_eq!(
        records_of(&pool, z).await,
        [r("www", "A", "203.0.113.7")],
        "the old name's records went with it"
    );
    let (status, body) = e.send(&root, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["zone"].is_null());
    assert_eq!(body["wanted"].as_array().unwrap().len(), 2);
    assert!(
        body["advice"][0].as_str().unwrap().contains("registrar"),
        "{body}"
    );
    let (status, body) = e.send(&root, "POST", &path, Some(json!({}))).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "zone_not_in_panel")
    );

    // A CNAME at the name is not overwritten.
    set_host(&pool, a, "alias.example.invalid").await;
    sqlx::query(
        "INSERT INTO dns_records (zone_id, name, rtype, content) VALUES ($1, 'alias', 'CNAME', 'www.example.invalid')",
    )
    .bind(z)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = e.send(&root, "POST", &path, Some(json!({}))).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "hostname_is_cname")
    );
    assert_eq!(records_of(&pool, z).await.len(), 2);
}
