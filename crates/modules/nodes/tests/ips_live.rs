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
use serde_json::Value;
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

#[allow(dead_code)]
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
