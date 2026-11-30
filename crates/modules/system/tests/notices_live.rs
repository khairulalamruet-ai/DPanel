//! Server utilities, Notices, against a real database: the notices come from the nodes, their
//! readings, their services, their bandwidth and the mail server, and an administrator can put one
//! away for themselves only.
//!
//! Ignored by default; run with DATABASE_URL (superuser), REDIS_URL and `--include-ignored`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use builtpanel_cache::RedisHandle;
use builtpanel_database::rbac::assign_role;
use builtpanel_mod_system::{
    notices,
    update::{UpdateConfig, UpdateState},
};
use builtpanel_session::{CSRF_HEADER, NewSession, SessionConfig, SessionStore, set_cookie};
use builtpanel_settings::SettingsRegistry;
use secrecy::SecretString;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";

struct Browser {
    cookie: String,
    csrf: String,
}

struct Env {
    app: Router,
    sessions: SessionStore,
}

fn env(pool: &PgPool) -> Env {
    let url = std::env::var("REDIS_URL").expect("REDIS_URL must be set");
    let redis = RedisHandle::new(&SecretString::from(url)).expect("valid REDIS_URL");
    let sessions = SessionStore::new(redis, pool.clone(), SessionConfig::default());
    let root = std::env::temp_dir().join(format!("bp-notices-{}", Uuid::now_v7()));
    let state = UpdateState {
        db: pool.clone(),
        sessions: sessions.clone(),
        config: Arc::new(UpdateConfig {
            repo: "owner/name".to_owned(),
            request_dir: root.join("request"),
            status_dir: root.join("status"),
            token_file: None,
        }),
        settings: Arc::new(SettingsRegistry::build(vec![]).unwrap()),
    };
    Env {
        app: notices::router().with_state(state),
        sessions,
    }
}

async fn admin(pool: &PgPool, name: &str, roles: &[&str]) -> Uuid {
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

    async fn send(
        &self,
        who: &Browser,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &who.cookie)
            .header(CSRF_HEADER, &who.csrf);
        let req = match body {
            Some(v) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => req.body(Body::empty()).unwrap(),
        };
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

fn kinds(list: &Value) -> Vec<String> {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["kind"].as_str().unwrap().to_owned())
        .collect()
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL and Redis"]
async fn notices_come_from_the_nodes_and_settings_and_are_put_away_per_administrator(pool: PgPool) {
    let e = env(&pool);
    let root = e
        .sign_in(admin(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let other = e
        .sign_in(admin(&pool, "other", &["super_admin"]).await)
        .await;
    let plain = e.sign_in(admin(&pool, "plain", &[]).await).await;
    assert_eq!(
        e.send(&plain, "GET", "/api/v1/admin/notices", None).await.0,
        StatusCode::FORBIDDEN
    );

    // Nothing but the missing mail server.
    let (status, list) = e.send(&root, "GET", "/api/v1/admin/notices", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(kinds(&list), ["smtp_missing"]);

    // An offline node, an online one with a full disk, a stopped service and a bandwidth alert.
    let down: Uuid = sqlx::query_scalar(
        "INSERT INTO nodes (name, status) VALUES ('down1', 'offline') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let full: Uuid = sqlx::query_scalar(
        "INSERT INTO nodes (name, status) VALUES ('full1', 'online') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_usage_minute (node_id, at, cpus, cpu_busy_millis, memory_used_bytes, memory_total_bytes, swap_used_bytes, load1_x100, disk_used_bytes, disk_total_bytes, containers, cpu_busy_jiffies, cpu_total_jiffies)
         VALUES ($1, now(), 2, 100, 950, 1000, 0, 10, 96, 100, 1, 1, 2),
                ($1, now() - interval '5 minutes', 2, 100, 10, 1000, 0, 10, 10, 100, 1, 1, 2)",
    )
    .bind(full)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO node_services (node_id, name, state) VALUES ($1, 'database', 'stopped'), ($1, 'sftp', 'running')")
        .bind(full)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO node_bandwidth (node_id, alert_gb, alerted_month)
         VALUES ($1, 5, date_trunc('month', now() AT TIME ZONE 'UTC')::date)",
    )
    .bind(full)
    .execute(&pool)
    .await
    .unwrap();
    let (_, list) = e.send(&root, "GET", "/api/v1/admin/notices", None).await;
    let k = kinds(&list);
    for want in [
        "node_offline",
        "disk_high",
        "memory_high",
        "service_down",
        "bandwidth_alert",
        "smtp_missing",
    ] {
        assert!(k.contains(&want.to_owned()), "{want} in {k:?}");
    }
    // The most serious first.
    assert_eq!(list["items"][0]["severity"], "critical");
    let disk = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["kind"] == "disk_high")
        .unwrap();
    assert_eq!(
        (disk["value"].clone(), disk["severity"].clone()),
        (json!(96), json!("critical"))
    );
    assert_eq!(disk["node_id"], json!(full));
    let service = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["kind"] == "service_down")
        .unwrap();
    assert_eq!(service["detail"], "database");
    let offline = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["kind"] == "node_offline")
        .unwrap();
    assert_eq!(offline["key"], format!("node_offline:{down}"));

    // Put away by one administrator, still there for the other.
    let key = format!("disk_high:{full}");
    for bad in [
        json!({"key": "", "days": 7}),
        json!({"key": "a b", "days": 7}),
        json!({"key": "x", "days": 0}),
        json!({"key": "x", "days": 91}),
    ] {
        assert_eq!(
            e.send(&root, "POST", "/api/v1/admin/notices/dismiss", Some(bad))
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        e.send(
            &root,
            "POST",
            "/api/v1/admin/notices/dismiss",
            Some(json!({"key": key}))
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let (_, mine) = e.send(&root, "GET", "/api/v1/admin/notices", None).await;
    assert!(!kinds(&mine).contains(&"disk_high".to_owned()));
    assert_eq!(mine["dismissed"], 1);
    let (_, theirs) = e.send(&other, "GET", "/api/v1/admin/notices", None).await;
    assert!(kinds(&theirs).contains(&"disk_high".to_owned()));
    // Once the time is up it shows again.
    sqlx::query("UPDATE notice_dismissals SET until = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, again) = e.send(&root, "GET", "/api/v1/admin/notices", None).await;
    assert!(kinds(&again).contains(&"disk_high".to_owned()));
}

/// Reads the real release site (set BUILTPANEL_TEST_NETWORK=1).
#[test]
#[ignore = "reads github.com"]
fn the_news_is_read_from_the_release_site() {
    if std::env::var("BUILTPANEL_TEST_NETWORK").is_err() {
        eprintln!("skipped: BUILTPANEL_TEST_NETWORK is not set");
        return;
    }
    let items =
        builtpanel_mod_system::update::fetch_news("khairulalamruet-ai/DPanel", None).unwrap();
    assert!(!items.is_empty());
    assert!(
        items
            .iter()
            .all(|i| i.url.starts_with("https://github.com/"))
    );
    eprintln!(
        "{} releases, newest {} ({})",
        items.len(),
        items[0].version,
        items[0].published_at
    );
}
