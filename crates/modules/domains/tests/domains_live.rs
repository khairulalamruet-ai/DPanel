//! Domains over HTTP, against real PostgreSQL and Redis.
//! Ignored by default; run with DATABASE_URL (superuser), REDIS_URL and `--include-ignored`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use builtpanel_cache::RedisHandle;
use builtpanel_database::{modules as db, rbac::assign_role};
use builtpanel_dns::mock::MockResolver;
use builtpanel_kernel::{Manifest, Module, ModuleMount, ModuleRoutes, Registry};
use builtpanel_mod_domains::{DomainsState, SETTINGS_SCHEMA, admin_router, client_router};
use builtpanel_session::{CSRF_HEADER, NewSession, SessionConfig, SessionStore, set_cookie};
use builtpanel_settings::{Scope, SettingsRegistry};
use secrecy::SecretString;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";
const ADMIN: &str = "/api/v1/admin/domains";
const CLIENT: &str = "/api/v1/client/domains";

struct Fake {
    manifest: Manifest,
    routes: Box<dyn Fn() -> ModuleRoutes + Send + Sync>,
}

impl Module for Fake {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn routes(&self) -> ModuleRoutes {
        (self.routes)()
    }
}

fn manifest(name: &str) -> Manifest {
    Manifest::parse(
        name,
        &format!(
            "[module]\nname = \"{name}\"\nversion = \"1.0.0\"\ntitle = {{ en = \"{name} title\" }}\ncategory = \"core\"\ncore = true\n"
        ),
    )
    .unwrap()
}

struct Env {
    app: Router,
    sessions: SessionStore,
    settings: Arc<SettingsRegistry>,
    resolver: MockResolver,
    /// The DNS server the panel compares with (T21.03).
    dns: builtpanel_dns::mock::MockProvider,
    /// The servers of the DNS cluster (T21.06).
    cluster: Cluster,
}

/// The servers of the DNS cluster: one mock per API address (T21.06). Any key but `good-key` is
/// refused, as PowerDNS refuses a wrong key; an address with `down` does not answer.
#[derive(Clone, Default)]
struct Cluster {
    servers: Arc<
        std::sync::Mutex<std::collections::BTreeMap<String, builtpanel_dns::mock::MockProvider>>,
    >,
}

impl Cluster {
    fn server(&self, url: &str) -> builtpanel_dns::mock::MockProvider {
        self.servers
            .lock()
            .unwrap()
            .entry(url.to_owned())
            .or_default()
            .clone()
    }
}

impl builtpanel_dns::cluster::ProviderFactory for Cluster {
    fn provider(
        &self,
        api_url: &str,
        _server_id: &str,
        api_key: SecretString,
    ) -> Arc<dyn builtpanel_dns::DnsProvider> {
        use secrecy::ExposeSecret as _;
        let refused = builtpanel_dns::mock::MockProvider::new();
        if api_url.contains("down") {
            refused.fail_next(builtpanel_dns::DnsError::Unavailable(
                "connection refused".into(),
            ));
            return Arc::new(refused);
        }
        if api_key.expose_secret() != "good-key" {
            refused.fail_next(builtpanel_dns::DnsError::Rejected(
                "401 Unauthorized".into(),
            ));
            return Arc::new(refused);
        }
        Arc::new(self.server(api_url))
    }
}

/// The master key of the tests.
fn master_key() -> builtpanel_auth_core::secretbox::MasterKey {
    builtpanel_auth_core::secretbox::MasterKey::from_bytes(&[7u8; 32])
}

impl Env {
    /// The cluster's sync, as the control plane runs it.
    fn cluster_sync(&self, pool: &PgPool) -> builtpanel_dns::cluster::ClusterSync {
        builtpanel_dns::cluster::ClusterSync::new(
            pool.clone(),
            master_key(),
            Arc::new(self.cluster.clone()),
            Arc::new(vec!["ns1.example.net.".to_owned()]),
        )
    }
}

struct Browser {
    cookie: String,
    csrf: String,
}

async fn env(pool: &PgPool) -> Env {
    env_limited(pool, 1000).await
}

/// The environment with the TLS question limit set (per minute and address).
async fn env_limited(pool: &PgPool, ask_limit: u32) -> Env {
    let url = std::env::var("REDIS_URL").expect("REDIS_URL must be set");
    let redis = RedisHandle::new(&SecretString::from(url)).expect("valid REDIS_URL");
    let sessions = SessionStore::new(redis.clone(), pool.clone(), SessionConfig::default());
    let settings = Arc::new(
        SettingsRegistry::build(vec![(
            "domains".to_owned(),
            serde_json::from_str(SETTINGS_SCHEMA).unwrap(),
        )])
        .unwrap(),
    );
    let resolver = MockResolver::new();
    let dns = builtpanel_dns::mock::MockProvider::new();
    let cluster = Cluster::default();
    let ask_limiter = builtpanel_cache::ratelimit::RateLimiter::new(
        redis.clone(),
        format!("test-{}", Uuid::now_v7().simple()),
        ask_limit,
        std::time::Duration::from_secs(60),
    );
    let restart_limiter = builtpanel_cache::ratelimit::RateLimiter::new(
        redis.clone(),
        format!("test-restart-{}", Uuid::now_v7().simple()),
        builtpanel_mod_domains::services::RESTARTS_PER_MINUTE,
        std::time::Duration::from_secs(60),
    );
    let domains = Arc::new(Fake {
        manifest: manifest("domains"),
        routes: Box::new({
            let (pool, sessions, settings, resolver, ask_limiter, restart_limiter, dns, cluster) = (
                pool.clone(),
                sessions.clone(),
                settings.clone(),
                resolver.clone(),
                ask_limiter.clone(),
                restart_limiter.clone(),
                dns.clone(),
                cluster.clone(),
            );
            move || {
                let state = DomainsState {
                    db: pool.clone(),
                    sessions: sessions.clone(),
                    settings: settings.clone(),
                    resolver: Arc::new(resolver.clone()),
                    ask_limiter: ask_limiter.clone(),
                    restart_limiter: restart_limiter.clone(),
                    master_key: master_key(),
                    dns: Some(Arc::new(dns.clone())),
                    dns_factory: Arc::new(cluster.clone()),
                };
                ModuleRoutes {
                    admin: Some(admin_router().with_state(state.clone())),
                    client: Some(client_router().with_state(state.clone())),
                    public: Some(builtpanel_mod_domains::tls::public_router().with_state(state)),
                }
            }
        }),
    });
    let registry = Registry::build(vec![domains]).unwrap();
    let values: Vec<Value> = registry
        .modules()
        .iter()
        .map(|m| serde_json::to_value(m.manifest()).unwrap())
        .collect();
    let records: Vec<db::ModuleRecord<'_>> = registry
        .modules()
        .iter()
        .zip(&values)
        .map(|(m, json)| db::ModuleRecord {
            name: &m.manifest().module.name,
            version: &m.manifest().module.version,
            category: m.manifest().module.category.as_str(),
            core: m.manifest().module.core,
            manifest: json,
        })
        .collect();
    db::sync(pool, &records).await.unwrap();
    let mount = ModuleMount::new(registry, Router::new());
    mount.rebuild();
    mount.apply(&db::enabled_names(pool).await.unwrap().into_iter().collect());
    Env {
        app: mount.service(),
        sessions,
        settings,
        resolver,
        dns,
        cluster,
    }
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

    async fn call(
        &self,
        who: Option<&Browser>,
        method: &str,
        path: &str,
        body: Option<Value>,
        csrf: bool,
    ) -> (StatusCode, Value) {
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
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or_default()
}

/// A client account with a hosting account on the default plan.
async fn client(pool: &PgPool, name: &str, uid: i32) -> (Uuid, Uuid) {
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts (kind, username, email, password_hash)
         VALUES ('client', $1, $1 || '@example.com', $2) RETURNING id",
    )
    .bind(name)
    .bind(HASH)
    .fetch_one(pool)
    .await
    .unwrap();
    let node: Uuid = sqlx::query_scalar(
        "INSERT INTO nodes (name) VALUES ('node1') ON CONFLICT (name) DO UPDATE SET name = 'node1' RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let plan: Uuid = sqlx::query_scalar("SELECT id FROM plans WHERE is_default")
        .fetch_one(pool)
        .await
        .unwrap();
    let tenant: Uuid = sqlx::query_scalar(
        "INSERT INTO tenants (owner_account_id, node_id, plan_id, username, uid, status)
         VALUES ($1, $2, $3, $4, $5, 'active') RETURNING id",
    )
    .bind(account)
    .bind(node)
    .bind(plan)
    .bind(name)
    .bind(uid)
    .fetch_one(pool)
    .await
    .unwrap();
    (account, tenant)
}

fn domain(fqdn: &str) -> Value {
    json!({ "fqdn": fqdn })
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_client_adds_lists_changes_and_removes_its_own_domains(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let browser = e.sign_in(alice).await;
    assert_eq!(
        e.call(None, "GET", CLIENT, None, false).await.0,
        StatusCode::UNAUTHORIZED
    );

    // The first domain is the main one, the next ones are addons; names are normalised.
    let (status, main) = e
        .call(
            Some(&browser),
            "POST",
            CLIENT,
            Some(domain("Example.COM")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{main}");
    assert_eq!(
        (main["fqdn"].clone(), main["kind"].clone()),
        (json!("example.com"), json!("primary"))
    );
    assert_eq!(main["status"], "active");
    let (_, second) = e
        .call(
            Some(&browser),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "bücher.de", "docroot": "sites/books"})),
            true,
        )
        .await;
    assert_eq!(
        (
            second["kind"].clone(),
            second["fqdn"].clone(),
            second["unicode"].clone()
        ),
        (
            json!("addon"),
            json!("xn--bcher-kva.de"),
            json!("bücher.de")
        )
    );
    assert_eq!(second["docroot"], "sites/books");
    let main_id = main["id"].as_str().unwrap();
    let (status, blog) = e
        .call(
            Some(&browser),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "blog.example.com", "kind": "sub", "parent_domain_id": main_id, "docroot": "blog"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{blog}");
    let (_, alias) = e
        .call(
            Some(&browser),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "example.net", "kind": "alias", "parent_domain_id": main_id})),
            true,
        )
        .await;
    assert_eq!(alias["kind"], "alias");

    // List, filter, search, page.
    let (_, all) = e.call(Some(&browser), "GET", CLIENT, None, false).await;
    assert_eq!(all["total"], 4);
    let names: Vec<&str> = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["fqdn"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "blog.example.com",
            "example.com",
            "example.net",
            "xn--bcher-kva.de"
        ]
    );
    let (_, subs) = e
        .call(
            Some(&browser),
            "GET",
            &format!("{CLIENT}?kind=sub"),
            None,
            false,
        )
        .await;
    assert_eq!(subs["total"], 1);
    let (_, found) = e
        .call(
            Some(&browser),
            "GET",
            &format!("{CLIENT}?q=EXAMPLE"),
            None,
            false,
        )
        .await;
    assert_eq!(found["total"], 3);
    let (_, page) = e
        .call(
            Some(&browser),
            "GET",
            &format!("{CLIENT}?limit=2&offset=3"),
            None,
            false,
        )
        .await;
    assert_eq!(
        (
            page["items"].as_array().unwrap().len(),
            page["total"].clone()
        ),
        (1, json!(4))
    );
    for bad in ["limit=0", "limit=999", "kind=nope", "status=x", "offset=-1"] {
        let (status, _) = e
            .call(
                Some(&browser),
                "GET",
                &format!("{CLIENT}?{bad}"),
                None,
                false,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }

    // The document root: plain relative paths only.
    let blog_path = format!("{CLIENT}/{}", blog["id"].as_str().unwrap());
    let (status, changed) = e
        .call(
            Some(&browser),
            "PATCH",
            &blog_path,
            Some(json!({"docroot": "apps/blog"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["docroot"], "apps/blog");
    for bad in ["../etc", "/abs", "a//b"] {
        let (status, _) = e
            .call(
                Some(&browser),
                "PATCH",
                &blog_path,
                Some(json!({"docroot": bad})),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }

    // Bad names say what is wrong; nothing is added.
    for (name, want) in [
        ("com", "domain_not_registrable"),
        ("localhost.test", "domain_unknown_suffix"),
        ("1.2.3.4", "domain_is_ip_address"),
        ("exa mple.com", "invalid_domain"),
    ] {
        let (status, b) = e
            .call(Some(&browser), "POST", CLIENT, Some(domain(name)), true)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert_eq!(b["errors"][0]["code"], want, "{name}: {b}");
    }
    let (status, b) = e
        .call(
            Some(&browser),
            "POST",
            CLIENT,
            Some(domain("example.com")),
            true,
        )
        .await;
    assert_eq!((status, code(&b)), (StatusCode::CONFLICT, "domain_taken"));
    let (status, b) = e
        .call(
            Some(&browser),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "second-main.org", "kind": "primary"})),
            true,
        )
        .await;
    assert_eq!((status, code(&b)), (StatusCode::CONFLICT, "primary_exists"));
    let (status, _) = e
        .call(
            Some(&browser),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "x.example.com", "kind": "sub"})),
            true,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a subdomain names its parent"
    );
    let (status, _) = e
        .call(
            Some(&browser),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "elsewhere.org", "kind": "sub", "parent_domain_id": main_id})),
            true,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "and lies below it"
    );

    // Removing: the main domain stays while others exist; a subdomain goes alone.
    let (status, b) = e
        .call(
            Some(&browser),
            "DELETE",
            &format!("{CLIENT}/{main_id}"),
            None,
            true,
        )
        .await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::CONFLICT, "primary_has_domains")
    );
    assert_eq!(
        e.call(Some(&browser), "DELETE", &blog_path, None, true)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(Some(&browser), "GET", &blog_path, None, false)
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // The log has it, naming the account and the domain.
    let actions: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT action, target_id FROM audit_logs WHERE action LIKE 'domain.%' ORDER BY at, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(actions.iter().filter(|a| a.0 == "domain.added").count() == 4);
    assert!(actions.iter().any(|a| a.0 == "domain.docroot_changed"));
    assert!(
        actions
            .iter()
            .any(|a| a.0 == "domain.deleted" && a.1.as_deref() == blog["id"].as_str())
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn one_account_cannot_see_or_touch_or_build_below_anothers_domains(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let main_id = main["id"].as_str().unwrap().to_owned();

    // The DoD: someone else's subdomain is a 409.
    for (name, kind) in [
        ("shop.example.com", "addon"),
        ("shop.example.com", "primary"),
        ("a.b.example.com", "addon"),
    ] {
        let (status, body) = e
            .call(
                Some(&b),
                "POST",
                CLIENT,
                Some(json!({"fqdn": name, "kind": kind})),
                true,
            )
            .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "domain_owned_by_other"),
            "{name}"
        );
    }
    // Using her domain as a parent looks like using a domain that is not there.
    let (status, body) = e
        .call(
            Some(&b),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "www.example.com", "kind": "sub", "parent_domain_id": main_id})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["errors"][0]["code"], "parent_not_found");
    // Her domain is invisible to him.
    let path = format!("{CLIENT}/{main_id}");
    assert_eq!(
        e.call(Some(&b), "GET", &path, None, false).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(
            Some(&b),
            "PATCH",
            &path,
            Some(json!({"docroot": "x"})),
            true
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(Some(&b), "DELETE", &path, None, true).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, list) = e.call(Some(&b), "GET", CLIENT, None, false).await;
    assert_eq!(list["total"], 0);
    // His own look-alike is fine.
    let (status, _) = e
        .call(
            Some(&b),
            "POST",
            CLIENT,
            Some(domain("myexample.com")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    // With sharing permitted by the administrator, he may host a subdomain of hers.
    let mut tx = pool.begin().await.unwrap();
    builtpanel_settings::set(
        &e.settings,
        &mut tx,
        "domains",
        Scope::Global,
        json!({"permit_subdomain_sharing": true})
            .as_object()
            .unwrap(),
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (status, _) = e
        .call(
            Some(&b),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "shop.example.com", "kind": "addon"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn the_plan_limits_the_number_of_domains_and_subdomains_and_must_include_the_feature(
    pool: PgPool,
) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let plan: Uuid = sqlx::query_scalar("SELECT plan_id FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();

    // Two names and one subdomain.
    sqlx::query(
        "UPDATE plans SET limits = '{\"max_domains\": 2, \"max_subdomains\": 1}' WHERE id = $1",
    )
    .bind(plan)
    .execute(&pool)
    .await
    .unwrap();
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (status, _) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("two.com")), true)
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("three.com")), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "limit_reached"),
        "{body}"
    );
    let sub = |name: &str| json!({"fqdn": name, "kind": "sub", "parent_domain_id": main["id"]});
    let (status, _) = e
        .call(Some(&a), "POST", CLIENT, Some(sub("a.example.com")), true)
        .await;
    assert_eq!(status, StatusCode::CREATED, "subdomains count apart");
    let (status, body) = e
        .call(Some(&a), "POST", CLIENT, Some(sub("b.example.com")), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "limit_reached")
    );
    // Aliases count with the domains.
    let (status, _) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "alias.org", "kind": "alias", "parent_domain_id": main["id"]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Unlimited, and a plan that does not list the limit gets the module default (10).
    sqlx::query(
        "UPDATE plans SET limits = '{\"max_domains\": -1, \"max_websites\": -1}' WHERE id = $1",
    )
    .bind(plan)
    .execute(&pool)
    .await
    .unwrap();
    for i in 0..15 {
        let (status, body) = e
            .call(
                Some(&a),
                "POST",
                CLIENT,
                Some(domain(&format!("site{i}.org"))),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{i}: {body}");
    }
    sqlx::query("UPDATE plans SET limits = '{}' WHERE id = $1")
        .bind(plan)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("over.org")), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "limit_reached"),
        "17 names are over the default of 10"
    );

    // A plan without the feature cannot add domains at all.
    let set: Uuid = sqlx::query_scalar(
        "INSERT INTO feature_sets (name, features) VALUES ('nodomains', '{}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE plans SET feature_set_id = $2, limits = '{\"max_domains\": -1}' WHERE id = $1",
    )
    .bind(plan)
    .bind(set)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("nope.org")), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn the_plan_limits_the_number_of_websites_but_not_aliases(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let plan: Uuid = sqlx::query_scalar("SELECT plan_id FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE plans SET limits = '{\"max_domains\": -1, \"max_subdomains\": -1, \"max_websites\": 2}' WHERE id = $1",
    )
    .bind(plan)
    .execute(&pool)
    .await
    .unwrap();
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (status, _) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("two.com")), true)
        .await;
    assert_eq!(status, StatusCode::CREATED);
    // A third site, of any kind, is over the limit.
    let (status, body) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("three.com")), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "limit_reached"),
        "{body}"
    );
    let (status, body) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "a.example.com", "kind": "sub", "parent_domain_id": main["id"]})),
            true,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "limit_reached"),
        "{body}"
    );
    // An alias serves the site it points at, so it is not a website of its own.
    let (status, body) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "alias.org", "kind": "alias", "parent_domain_id": main["id"]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn blocked_names_are_refused_and_administrators_manage_any_domain(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let plain = e
        .sign_in(account(&pool, "plainadmin", &["admin"]).await)
        .await;

    // Blocked by the administrator: the name and everything below it.
    let mut tx = pool.begin().await.unwrap();
    builtpanel_settings::set(
        &e.settings,
        &mut tx,
        "domains",
        Scope::Global,
        json!({"blocked_domains": "Blocked.org,\n gov"})
            .as_object()
            .unwrap(),
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    for name in ["blocked.org", "www.blocked.org", "agency.gov"] {
        let (status, body) = e
            .call(Some(&a), "POST", CLIENT, Some(domain(name)), true)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert_eq!(body["errors"][0]["code"], "domain_blocked", "{name}");
    }
    assert_eq!(
        e.call(
            Some(&a),
            "POST",
            CLIENT,
            Some(domain("notblocked.org")),
            true
        )
        .await
        .0,
        StatusCode::CREATED
    );

    // Administrators: permissions, adding for a user, listing everyone's, suspending.
    let (status, b) = e.call(Some(&plain), "GET", ADMIN, None, false).await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::FORBIDDEN, "permission_denied")
    );
    let (status, b) = e.call(Some(&root), "GET", CLIENT, None, false).await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::FORBIDDEN, "client_only"),
        "administrators use the admin routes"
    );
    let (status, b) = e.call(Some(&a), "GET", ADMIN, None, false).await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::FORBIDDEN, "permission_denied"),
        "a client is not an administrator"
    );
    let (status, added) = e
        .call(
            Some(&root),
            "POST",
            ADMIN,
            Some(json!({"user_id": alice, "fqdn": "byadmin.org", "docroot": "web"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    assert_eq!(added["tenant_username"], "alice");
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            ADMIN,
            Some(json!({"user_id": Uuid::now_v7(), "fqdn": "ghost.org"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, bobby_domains) = {
        let (bobby, _) = client(&pool, "bobby", 10_001).await;
        let b = e.sign_in(bobby).await;
        e.call(Some(&b), "POST", CLIENT, Some(domain("bobbys.org")), true)
            .await;
        e.call(
            Some(&root),
            "GET",
            &format!("{ADMIN}?user_id={bobby}"),
            None,
            false,
        )
        .await
    };
    assert_eq!(bobby_domains["total"], 1);
    let (_, all) = e.call(Some(&root), "GET", ADMIN, None, false).await;
    assert_eq!(all["total"], 3);

    let id = added["id"].as_str().unwrap();
    let (status, s) = e
        .call(
            Some(&root),
            "POST",
            &format!("{ADMIN}/{id}/suspend"),
            None,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{s}");
    assert_eq!(s["status"], "suspended");
    assert!(s["suspended_at"].is_string());
    let (_, suspended) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ADMIN}?status=suspended"),
            None,
            false,
        )
        .await;
    assert_eq!(suspended["total"], 1);
    // The client sees it but has no way to undo it.
    let (_, seen) = e
        .call(Some(&a), "GET", &format!("{CLIENT}/{id}"), None, false)
        .await;
    assert_eq!(seen["status"], "suspended");
    let (status, _) = e
        .call(
            Some(&a),
            "POST",
            &format!("{CLIENT}/{id}/unsuspend"),
            None,
            true,
        )
        .await;
    assert!(matches!(
        status,
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
    ));
    let (_, s) = e
        .call(
            Some(&root),
            "POST",
            &format!("{ADMIN}/{id}/unsuspend"),
            None,
            true,
        )
        .await;
    assert_eq!(
        (s["status"].clone(), s["suspended_at"].clone()),
        (json!("active"), Value::Null)
    );
    assert_eq!(
        e.call(Some(&root), "DELETE", &format!("{ADMIN}/{id}"), None, true)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let _ = tenant;
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn redirects_can_be_added_changed_and_removed_and_loops_are_caught(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (_, www) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "www.example.com", "kind": "sub", "parent_domain_id": main["id"]})),
            true,
        )
        .await;
    let path = format!("{CLIENT}/{}/redirects", main["id"].as_str().unwrap());
    let www_path = format!("{CLIENT}/{}/redirects", www["id"].as_str().unwrap());
    let add = |p: String, source: &str, target: &str| {
        let (e, a) = (&e, &a);
        let body = json!({"source_path": source, "target": target});
        async move { e.call(Some(a), "POST", &p, Some(body), true).await }
    };

    // Add, with the default code, and list.
    let (status, r) = add(path.clone(), "/old", "/new").await;
    assert_eq!(status, StatusCode::CREATED, "{r}");
    assert_eq!(
        (r["code"].clone(), r["source_path"].clone()),
        (json!(301), json!("/old"))
    );
    let (status, r2) = e
        .call(Some(&a), "POST", &path, Some(json!({"source_path": "/promo", "target": "https://example.org/sale?x=1", "code": 302})), true)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{r2}");
    let (_, list) = e.call(Some(&a), "GET", &path, None, false).await;
    let sources: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["source_path"].as_str().unwrap())
        .collect();
    assert_eq!(sources, ["/old", "/promo"]);

    // Bad input says what is wrong.
    for (source, target, field) in [
        ("old", "/new", "source_path"),
        ("/a?x=1", "/new", "source_path"),
        ("/z", "javascript:alert(1)", "target"),
        ("/z", "//evil.example/x", "target"),
        ("/z", "https://user:pw@example.org/", "target"),
        ("/z", "", "target"),
    ] {
        let (status, body) = add(path.clone(), source, target).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{source} {target}"
        );
        assert_eq!(
            body["errors"][0]["field"], field,
            "{source} {target}: {body}"
        );
    }
    let (status, body) = e
        .call(
            Some(&a),
            "POST",
            &path,
            Some(json!({"source_path": "/z", "target": "/y", "code": 303})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["errors"][0]["code"], "invalid_redirect_code");
    let (status, body) = add(path.clone(), "/old", "/other").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "redirect_exists")
    );

    // Change the target and the code; the path stays.
    let one = format!("{path}/{}", r["id"].as_str().unwrap());
    let (status, changed) = e
        .call(
            Some(&a),
            "PATCH",
            &one,
            Some(json!({"target": "https://example.net/", "code": 308})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        (changed["target"].clone(), changed["code"].clone()),
        (json!("https://example.net/"), json!(308))
    );
    let (status, _) = e.call(Some(&a), "PATCH", &one, Some(json!({})), true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Loops: back to itself, around two paths, around two domains.
    let (status, body) = add(path.clone(), "/self", "/self").await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("redirect_loop")),
        "{body}"
    );
    assert_eq!(add(path.clone(), "/a", "/b").await.0, StatusCode::CREATED);
    let (status, body) = add(path.clone(), "/b", "/a").await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("redirect_loop"))
    );
    let message = body["errors"][0]["message"].as_str().unwrap();
    assert!(
        message.contains("example.com/b -> example.com/a -> example.com/b"),
        "{message}"
    );
    // The query string does not hide a loop, and a longer way round does not either.
    assert_eq!(
        add(path.clone(), "/c", "/d?x=1").await.0,
        StatusCode::CREATED
    );
    assert_eq!(add(path.clone(), "/d", "/e").await.0, StatusCode::CREATED);
    let (status, body) = add(path.clone(), "/e", "/c").await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("redirect_loop"))
    );
    // Across names: example.com -> www.example.com -> example.com.
    assert_eq!(
        add(path.clone(), "/", "https://www.example.com/").await.0,
        StatusCode::CREATED
    );
    let (status, body) = add(www_path.clone(), "/", "https://example.com/").await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("redirect_loop")),
        "{body}"
    );
    // Changing an existing redirect cannot close a circle either.
    let (_, list) = e.call(Some(&a), "GET", &path, None, false).await;
    let id_of = |p: &str| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["source_path"] == p)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (status, body) = e
        .call(
            Some(&a),
            "PATCH",
            &format!("{path}/{}", id_of("/d")),
            Some(json!({"target": "/c"})),
            true,
        )
        .await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("redirect_loop"))
    );
    // A redirect leaving the panel's domains is fine.
    assert_eq!(
        add(www_path.clone(), "/", "https://elsewhere.example.org/")
            .await
            .0,
        StatusCode::CREATED
    );

    // A very long chain is refused rather than followed for ever.
    let mut last = StatusCode::CREATED;
    let mut body = Value::Null;
    for i in (0..14).rev() {
        let (status, b2) = add(path.clone(), &format!("/hop{i}"), &format!("/hop{}", i + 1)).await;
        if status != StatusCode::CREATED {
            (last, body) = (status, b2);
            break;
        }
    }
    assert_eq!(last, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["errors"][0]["code"], "redirect_chain_too_long",
        "{body}"
    );

    // Removing.
    assert_eq!(
        e.call(Some(&a), "DELETE", &one, None, true).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(Some(&a), "DELETE", &one, None, true).await.0,
        StatusCode::NOT_FOUND
    );

    // Somebody else's domain and redirects are not there; administrators see them all.
    assert_eq!(
        e.call(Some(&b), "GET", &path, None, false).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(
            Some(&b),
            "POST",
            &path,
            Some(json!({"source_path": "/x", "target": "/y"})),
            true
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let admin_path = format!("{ADMIN}/{}/redirects", main["id"].as_str().unwrap());
    let (status, theirs) = e.call(Some(&root), "GET", &admin_path, None, false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(theirs["items"].as_array().unwrap().len() >= 5);
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            &admin_path,
            Some(json!({"source_path": "/byadmin", "target": "/new"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    // Redirects are a plan feature; looking is always allowed.
    let set: Uuid = sqlx::query_scalar(
        "INSERT INTO feature_sets (name, features) VALUES ('plain', '{domains}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE plans SET feature_set_id = $1 WHERE is_default")
        .bind(set)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = add(path.clone(), "/denied", "/x").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
    assert_eq!(
        e.call(Some(&a), "GET", &path, None, false).await.0,
        StatusCode::OK
    );

    // Audit.
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT action FROM audit_logs WHERE action LIKE 'redirect.%' ORDER BY action",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        ["redirect.added", "redirect.changed", "redirect.deleted"]
    );
}

async fn zone_lines(pool: &PgPool, zone_name: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT r.name || ' ' || r.rtype || ' ' || r.content || coalesce(' p' || r.priority, '')
         FROM dns_records r JOIN dns_zones z ON z.id = r.zone_id
         WHERE z.name = $1 ORDER BY r.name, r.rtype, r.content",
    )
    .bind(zone_name)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_new_domain_gets_a_zone_from_the_default_template(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    sqlx::query("UPDATE nodes SET public_ip = '192.0.2.10'")
        .execute(&pool)
        .await
        .unwrap();

    // IPv4 only: the AAAA line is left out.
    let (status, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{main}");
    assert_eq!(
        zone_lines(&pool, "example.com").await,
        [
            "@ A 192.0.2.10",
            "@ MX example.com. p10",
            "@ TXT v=spf1 a mx ~all",
            "www CNAME example.com."
        ]
    );
    let zone: (String, String) =
        sqlx::query_as("SELECT status, provider FROM dns_zones WHERE name = 'example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        zone,
        ("pending".to_owned(), "powerdns".to_owned()),
        "not pushed to the DNS server yet"
    );

    // A subdomain puts its address into the parent's zone, and takes it out when it goes.
    let (_, blog) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(
                json!({"fqdn": "blog.example.com", "kind": "sub", "parent_domain_id": main["id"]}),
            ),
            true,
        )
        .await;
    assert!(
        zone_lines(&pool, "example.com")
            .await
            .contains(&"blog A 192.0.2.10".to_owned())
    );
    let zones: i64 = sqlx::query_scalar("SELECT count(*) FROM dns_zones")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(zones, 1, "a subdomain has no zone of its own");
    let path = format!("{CLIENT}/{}", blog["id"].as_str().unwrap());
    assert_eq!(
        e.call(Some(&a), "DELETE", &path, None, true).await.0,
        StatusCode::NO_CONTENT
    );
    assert!(
        !zone_lines(&pool, "example.com")
            .await
            .iter()
            .any(|l| l.starts_with("blog "))
    );

    // Addons and aliases have zones of their own; both address kinds appear when the node has IPv6.
    sqlx::query("UPDATE nodes SET public_ip = '2001:db8::10'")
        .execute(&pool)
        .await
        .unwrap();
    e.call(Some(&a), "POST", CLIENT, Some(domain("second.org")), true)
        .await;
    assert_eq!(
        zone_lines(&pool, "second.org").await,
        [
            "@ AAAA 2001:db8::10",
            "@ MX second.org. p10",
            "@ TXT v=spf1 a mx ~all",
            "www CNAME second.org."
        ]
    );
    e.call(
        Some(&a),
        "POST",
        CLIENT,
        Some(json!({"fqdn": "alias.net", "kind": "alias", "parent_domain_id": main["id"]})),
        true,
    )
    .await;
    assert!(!zone_lines(&pool, "alias.net").await.is_empty());

    // No address known for the server: the zone is made, without address records.
    sqlx::query("UPDATE nodes SET public_ip = NULL")
        .execute(&pool)
        .await
        .unwrap();
    e.call(Some(&a), "POST", CLIENT, Some(domain("noaddr.com")), true)
        .await;
    let lines = zone_lines(&pool, "noaddr.com").await;
    assert!(
        lines
            .iter()
            .all(|l| !l.contains(" A ") && !l.contains(" AAAA ")),
        "{lines:?}"
    );
    assert_eq!(lines.len(), 3);

    // The zone goes with its domain.
    let id = main["id"].as_str().unwrap();
    for sub_id in sqlx::query_scalar::<_, Uuid>("SELECT id FROM domains WHERE kind <> 'primary'")
        .fetch_all(&pool)
        .await
        .unwrap()
    {
        e.call(
            Some(&a),
            "DELETE",
            &format!("{CLIENT}/{sub_id}"),
            None,
            true,
        )
        .await;
    }
    assert_eq!(
        e.call(Some(&a), "DELETE", &format!("{CLIENT}/{id}"), None, true)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM dns_zones")
        .fetch_one(&pool)
        .await
        .unwrap();
    let records: i64 = sqlx::query_scalar("SELECT count(*) FROM dns_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((left, records), (0, 0));
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_edit_the_zone_templates_new_zones_start_from(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let plain = e
        .sign_in(account(&pool, "plainadmin", &["admin"]).await)
        .await;
    const T: &str = "/api/v1/admin/dns/templates";
    sqlx::query("UPDATE nodes SET public_ip = '192.0.2.10'")
        .execute(&pool)
        .await
        .unwrap();

    let (status, b) = e.call(Some(&plain), "GET", T, None, false).await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::FORBIDDEN, "permission_denied")
    );
    assert_eq!(
        e.call(Some(&a), "GET", T, None, false).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, list) = e.call(Some(&root), "GET", T, None, false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"][0]["name"], "default");
    assert_eq!(
        (
            list["items"][0]["is_default"].clone(),
            list["items"][0]["built_in"].clone()
        ),
        (json!(true), json!(true))
    );
    assert_eq!(list["items"][0]["records"].as_array().unwrap().len(), 5);
    let default_id = list["items"][0]["id"].as_str().unwrap().to_owned();

    // Bad templates say which record is wrong; nothing is saved.
    for (records, want) in [
        (
            json!([{"name": "@", "type": "A", "content": "not-an-ip"}]),
            "invalid_ipv4",
        ),
        (
            json!([{"name": "@", "type": "A", "content": "{{oops}}"}]),
            "unknown_variable",
        ),
        (
            json!([{"name": "www", "type": "A", "content": "192.0.2.1"}, {"name": "www", "type": "CNAME", "content": "x.org."}]),
            "cname_conflict",
        ),
        (
            json!([{"name": "@", "type": "MX", "content": "m.example.com."}]),
            "priority_required",
        ),
    ] {
        let (status, body) = e
            .call(
                Some(&root),
                "POST",
                T,
                Some(json!({"name": "bad", "records": records})),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{records}");
        assert_eq!(body["errors"][0]["code"], want, "{body}");
    }
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            T,
            Some(json!({"name": "Bad Name", "records": []})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A new template, made the default: the next zone starts from it.
    let (status, created) = e
        .call(
            Some(&root),
            "POST",
            T,
            Some(json!({
                "name": "minimal",
                "description": "Just the site",
                "is_default": true,
                "records": [
                    {"name": "@", "type": "A", "content": "{{ipv4}}", "ttl": 300},
                    {"name": "@", "type": "TXT", "content": "managed by {{domain}}"}
                ]
            })),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["is_default"], true);
    let (status, b) = e
        .call(
            Some(&root),
            "POST",
            T,
            Some(json!({"name": "minimal", "records": []})),
            true,
        )
        .await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::CONFLICT, "template_name_taken")
    );
    e.call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    assert_eq!(
        zone_lines(&pool, "example.com").await,
        ["@ A 192.0.2.10", "@ TXT managed by example.com"]
    );
    let ttl: i32 = sqlx::query_scalar("SELECT ttl FROM dns_records WHERE rtype = 'A'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(ttl, 300);
    let (_, defaults) = e.call(Some(&root), "GET", T, None, false).await;
    let flagged: Vec<&str> = defaults["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["is_default"] == true)
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(flagged, ["minimal"], "only one default");

    // Changing a template does not touch zones that exist.
    let minimal = format!("{T}/{}", created["id"].as_str().unwrap());
    let (status, updated) = e
        .call(Some(&root), "PUT", &minimal, Some(json!({"name": "minimal", "records": [{"name": "@", "type": "A", "content": "{{ipv4}}"}], "is_default": true})), true)
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(zone_lines(&pool, "example.com").await.len(), 2);
    // The built-in one keeps its name and cannot be deleted; the default cannot be deleted.
    let built_in = format!("{T}/{default_id}");
    let (status, b) = e
        .call(
            Some(&root),
            "PUT",
            &built_in,
            Some(json!({"name": "renamed", "records": []})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    let (status, b) = e.call(Some(&root), "DELETE", &built_in, None, true).await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::CONFLICT, "template_built_in")
    );
    let (status, b) = e.call(Some(&root), "DELETE", &minimal, None, true).await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::CONFLICT, "template_is_default")
    );
    // Back to the built-in default, then the other one can go.
    let (status, _) = e
        .call(Some(&root), "PUT", &built_in, Some(json!({"name": "default", "records": [{"name": "@", "type": "A", "content": "{{ipv4}}"}], "is_default": true})), true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        e.call(Some(&root), "DELETE", &minimal, None, true).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(Some(&root), "DELETE", &minimal, None, true).await.0,
        StatusCode::NOT_FOUND
    );

    let actions: Vec<String> = sqlx::query_scalar("SELECT DISTINCT action FROM audit_logs WHERE action LIKE 'admin.dns_template_%' ORDER BY action")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        actions,
        [
            "admin.dns_template_created",
            "admin.dns_template_deleted",
            "admin.dns_template_updated"
        ]
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn dns_records_are_added_changed_and_removed_with_clear_errors(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    sqlx::query("UPDATE nodes SET public_ip = '192.0.2.10'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (_, blog) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(
                json!({"fqdn": "blog.example.com", "kind": "sub", "parent_domain_id": main["id"]}),
            ),
            true,
        )
        .await;
    let path = format!("{CLIENT}/{}/dns/records", main["id"].as_str().unwrap());

    // The zone made from the template is there, and says it has not reached the server.
    let (status, list) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        (list["zone"]["name"].clone(), list["zone"]["status"].clone()),
        (json!("example.com"), json!("pending"))
    );
    let names: Vec<String> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            format!(
                "{} {}",
                r["name"].as_str().unwrap(),
                r["type"].as_str().unwrap()
            )
        })
        .collect();
    assert!(
        names.contains(&"www CNAME".to_owned()) && names.contains(&"@ MX".to_owned()),
        "{names:?}"
    );
    let www = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "www")
        .unwrap();
    assert_eq!(www["fqdn"], "www.example.com");

    // Add one of every type.
    sqlx::query("UPDATE dns_zones SET status = 'active'")
        .execute(&pool)
        .await
        .unwrap();
    let add = |body: Value| {
        let (e, a, path) = (&e, &a, path.clone());
        async move { e.call(Some(a), "POST", &path, Some(body), true).await }
    };
    for body in [
        json!({"name": "api", "type": "A", "content": "192.0.2.20", "ttl": 300}),
        json!({"name": "api", "type": "AAAA", "content": "2001:DB8::20"}),
        json!({"name": "mail", "type": "A", "content": "192.0.2.30"}),
        json!({"name": "@", "type": "MX", "content": "mail.example.com", "priority": 20}),
        json!({"name": "_dmarc", "type": "TXT", "content": "v=DMARC1; p=none"}),
        json!({"name": "_sip._tcp", "type": "SRV", "content": "10 5060 sip.example.com", "priority": 5}),
        json!({"name": "@", "type": "CAA", "content": "0 issue letsencrypt.org"}),
        json!({"name": "sub", "type": "NS", "content": "ns1.other.net"}),
        json!({"name": "*.wild", "type": "A", "content": "192.0.2.40"}),
    ] {
        let (status, r) = add(body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}: {r}");
    }
    let (_, r) = add(json!({"name": "CDN", "type": "cname", "content": "Edge.Example.NET"})).await;
    assert_eq!(
        (r["name"].clone(), r["type"].clone(), r["content"].clone()),
        (json!("cdn"), json!("CNAME"), json!("edge.example.net.")),
        "normalised"
    );
    let (_, listed) = e.call(Some(&a), "GET", &path, None, false).await;
    let aaaa = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["type"] == "AAAA" && r["name"] == "api")
        .unwrap();
    assert_eq!(aaaa["content"], "2001:db8::20");
    assert_eq!(
        listed["zone"]["status"], "pending",
        "a change marks the zone for the next push"
    );

    // Wrong records: 422, the field and what is wrong.
    for (body, field, code_) in [
        (
            json!({"name": "x", "type": "A", "content": "256.0.0.1"}),
            "content",
            "invalid_ipv4",
        ),
        (
            json!({"name": "x", "type": "AAAA", "content": "192.0.2.1"}),
            "content",
            "invalid_ipv6",
        ),
        (
            json!({"name": "x", "type": "A", "content": "192.0.2.1", "ttl": 5}),
            "ttl",
            "ttl_out_of_range",
        ),
        (
            json!({"name": "x", "type": "A", "content": "192.0.2.1", "ttl": 9_999_999}),
            "ttl",
            "ttl_out_of_range",
        ),
        (
            json!({"name": "x", "type": "MX", "content": "mail.example.com"}),
            "priority",
            "priority_required",
        ),
        (
            json!({"name": "x", "type": "A", "content": "192.0.2.1", "priority": 5}),
            "priority",
            "priority_not_allowed",
        ),
        (
            json!({"name": "x", "type": "TXT", "content": "say \"hi\""}),
            "content",
            "invalid_txt",
        ),
        (
            json!({"name": "x", "type": "SRV", "content": "5060 host", "priority": 1}),
            "content",
            "invalid_srv",
        ),
        (
            json!({"name": "x", "type": "CAA", "content": "0 badtag x.org"}),
            "content",
            "invalid_caa",
        ),
        (
            json!({"name": "bad name", "type": "A", "content": "192.0.2.1"}),
            "name",
            "invalid_record_name",
        ),
        (
            json!({"name": "x.", "type": "A", "content": "192.0.2.1"}),
            "name",
            "invalid_record_name",
        ),
        (
            json!({"name": "@", "type": "CNAME", "content": "x.org"}),
            "name",
            "cname_at_apex",
        ),
        (
            json!({"name": "@", "type": "NS", "content": "ns.x.org"}),
            "name",
            "apex_ns_reserved",
        ),
        (
            json!({"name": "x", "type": "SOA", "content": "x"}),
            "type",
            "unsupported_record_type",
        ),
        (
            json!({"name": "x", "type": "CNAME", "content": "a b"}),
            "content",
            "invalid_record_target",
        ),
    ] {
        let (status, body_) = add(body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {body_}");
        assert_eq!(
            (
                body_["errors"][0]["field"].clone(),
                body_["errors"][0]["code"].clone()
            ),
            (json!(field), json!(code_)),
            "{body}: {body_}"
        );
        assert!(!body_["errors"][0]["message"].as_str().unwrap().is_empty());
    }
    // Clashes with what is there: 409.
    for (body, want) in [
        (
            json!({"name": "www", "type": "A", "content": "192.0.2.50"}),
            "cname_conflict",
        ),
        (
            json!({"name": "api", "type": "CNAME", "content": "x.org"}),
            "cname_conflict",
        ),
        (
            json!({"name": "cdn", "type": "CNAME", "content": "other.org"}),
            "cname_conflict",
        ),
        (
            json!({"name": "api", "type": "A", "content": "192.0.2.20"}),
            "duplicate_record",
        ),
    ] {
        let (status, body_) = add(body.clone()).await;
        assert_eq!(
            (status, code(&body_)),
            (StatusCode::CONFLICT, want),
            "{body}: {body_}"
        );
    }
    assert_eq!(
        add(json!({"name": "api", "type": "A", "content": "192.0.2.21"}))
            .await
            .0,
        StatusCode::CREATED,
        "two A records at one name are fine"
    );

    // Change: content, TTL; the same checks apply.
    let id_of = |l: &Value, n: &str, t: &str, c: &str| {
        l["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == n && r["type"] == t && r["content"] == c)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (_, listed) = e.call(Some(&a), "GET", &path, None, false).await;
    let mail = format!("{path}/{}", id_of(&listed, "mail", "A", "192.0.2.30"));
    let (status, changed) = e
        .call(
            Some(&a),
            "PATCH",
            &mail,
            Some(json!({"content": "192.0.2.31", "ttl": 120})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        (
            changed["content"].clone(),
            changed["ttl"].clone(),
            changed["name"].clone()
        ),
        (json!("192.0.2.31"), json!(120), json!("mail"))
    );
    let (status, body_) = e
        .call(
            Some(&a),
            "PATCH",
            &mail,
            Some(json!({"content": "not-an-ip"})),
            true,
        )
        .await;
    assert_eq!(
        (status, body_["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_ipv4"))
    );
    let (status, _) = e
        .call(Some(&a), "PATCH", &mail, Some(json!({})), true)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let api2 = format!("{path}/{}", id_of(&listed, "api", "A", "192.0.2.21"));
    let (status, body_) = e
        .call(
            Some(&a),
            "PATCH",
            &api2,
            Some(json!({"content": "192.0.2.20"})),
            true,
        )
        .await;
    assert_eq!(
        (status, code(&body_)),
        (StatusCode::CONFLICT, "duplicate_record")
    );
    let mx = format!("{path}/{}", id_of(&listed, "@", "MX", "mail.example.com."));
    let (status, mxr) = e
        .call(Some(&a), "PATCH", &mx, Some(json!({"priority": 5})), true)
        .await;
    assert_eq!(
        (status, mxr["priority"].clone()),
        (StatusCode::OK, json!(5))
    );

    // Remove.
    assert_eq!(
        e.call(Some(&a), "DELETE", &api2, None, true).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(Some(&a), "DELETE", &api2, None, true).await.0,
        StatusCode::NOT_FOUND
    );

    // A subdomain's records are in its parent's zone; someone else's zone is not there.
    let blog_path = format!("{CLIENT}/{}/dns/records", blog["id"].as_str().unwrap());
    let (status, body_) = e.call(Some(&a), "GET", &blog_path, None, false).await;
    assert_eq!((status, code(&body_)), (StatusCode::CONFLICT, "no_zone"));
    assert_eq!(
        e.call(Some(&b), "GET", &path, None, false).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(
            Some(&b),
            "POST",
            &path,
            Some(json!({"name": "x", "type": "A", "content": "192.0.2.1"})),
            true
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Administrators see and change any zone.
    let admin_path = format!("{ADMIN}/{}/dns/records", main["id"].as_str().unwrap());
    let (status, theirs) = e.call(Some(&root), "GET", &admin_path, None, false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(theirs["items"].as_array().unwrap().len() > 8);
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            &admin_path,
            Some(json!({"name": "byadmin", "type": "A", "content": "192.0.2.77"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    // DNS editing is a plan feature; looking is always allowed.
    let set: Uuid = sqlx::query_scalar(
        "INSERT INTO feature_sets (name, features) VALUES ('nodns', '{domains}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE plans SET feature_set_id = $1 WHERE is_default")
        .bind(set)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body_) = add(json!({"name": "denied", "type": "A", "content": "192.0.2.1"})).await;
    assert_eq!(
        (status, code(&body_)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
    assert_eq!(
        e.call(Some(&a), "GET", &path, None, false).await.0,
        StatusCode::OK
    );

    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT action FROM audit_logs WHERE action LIKE 'dns.record_%' ORDER BY action",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "dns.record_added",
            "dns.record_changed",
            "dns.record_deleted"
        ]
    );
}

async fn set_nameservers(e: &Env, pool: &PgPool, values: Value) {
    let mut tx = pool.begin().await.unwrap();
    builtpanel_settings::set(
        &e.settings,
        &mut tx,
        "domains",
        Scope::Global,
        values.as_object().unwrap(),
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn clients_are_told_the_name_servers_and_can_check_their_domains(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (_, blog) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(
                json!({"fqdn": "blog.example.com", "kind": "sub", "parent_domain_id": main["id"]}),
            ),
            true,
        )
        .await;
    let check = format!("{CLIENT}/{}/dns/check", main["id"].as_str().unwrap());

    // Nothing set yet: the list is empty and a check says so without asking the DNS.
    let (status, list) = e
        .call(
            Some(&a),
            "GET",
            "/api/v1/client/dns/nameservers",
            None,
            false,
        )
        .await;
    assert_eq!(
        (status, list["nameservers"].clone()),
        (StatusCode::OK, json!([]))
    );
    let (status, got) = e.call(Some(&a), "POST", &check, None, true).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["status"], "not_configured");

    // The administrator sets them (any case, with or without the dot, blanks and repeats ignored).
    set_nameservers(&e, &pool, json!({"nameserver_1": "NS1.Panel.net.", "nameserver_2": "ns2.panel.net", "nameserver_3": "", "nameserver_4": "ns1.panel.net"})).await;
    let (_, list) = e
        .call(
            Some(&a),
            "GET",
            "/api/v1/client/dns/nameservers",
            None,
            false,
        )
        .await;
    assert_eq!(
        list["nameservers"],
        json!(["ns1.panel.net", "ns2.panel.net"])
    );
    let (_, list) = e
        .call(
            Some(&root),
            "GET",
            "/api/v1/admin/dns/nameservers",
            None,
            false,
        )
        .await;
    assert_eq!(
        list["nameservers"],
        json!(["ns1.panel.net", "ns2.panel.net"])
    );
    // Only valid host names can be saved.
    let mut tx = pool.begin().await.unwrap();
    let bad = builtpanel_settings::set(
        &e.settings,
        &mut tx,
        "domains",
        Scope::Global,
        json!({"nameserver_1": "not a name"}).as_object().unwrap(),
        None,
    )
    .await;
    assert!(bad.is_err());
    drop(tx);

    // A check asks the public DNS and compares; a repeat within seconds reuses the answer.
    sqlx::query("DELETE FROM dns_zones WHERE name = 'example.com' AND false")
        .execute(&pool)
        .await
        .unwrap();
    for (found, want, missing) in [
        (json!(["ns1.panel.net.", "ns2.panel.net."]), "ok", json!([])),
        (
            json!(["ns1.panel.net."]),
            "partial",
            json!(["ns2.panel.net"]),
        ),
        (
            json!(["ns.other.org."]),
            "mismatch",
            json!(["ns1.panel.net", "ns2.panel.net"]),
        ),
        (
            json!([]),
            "not_delegated",
            json!(["ns1.panel.net", "ns2.panel.net"]),
        ),
    ] {
        e.resolver.answer(
            "example.com",
            Ok(found
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()),
        );
        sqlx::query("UPDATE dns_zones SET delegation_checked_at = now() - interval '1 minute'")
            .execute(&pool)
            .await
            .unwrap();
        let (status, got) = e.call(Some(&a), "POST", &check, None, true).await;
        assert_eq!(status, StatusCode::OK, "{got}");
        assert_eq!(
            (
                got["status"].clone(),
                got["missing"].clone(),
                got["cached"].clone()
            ),
            (json!(want), missing, json!(false)),
            "{got}"
        );
        assert_eq!(got["expected"], json!(["ns1.panel.net", "ns2.panel.net"]));
    }
    let (_, again) = e.call(Some(&a), "POST", &check, None, true).await;
    assert_eq!(
        (again["cached"].clone(), again["status"].clone()),
        (json!(true), json!("not_delegated")),
        "within 15 seconds the answer is reused"
    );

    // A resolver that cannot be asked is a 503, not a guess.
    e.resolver.answer(
        "example.com",
        Err(builtpanel_dns::DnsError::Unavailable("timeout".into())),
    );
    sqlx::query("UPDATE dns_zones SET delegation_checked_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    let (status, body_) = e.call(Some(&a), "POST", &check, None, true).await;
    assert_eq!(
        (status, code(&body_)),
        (StatusCode::SERVICE_UNAVAILABLE, "dns_lookup_failed")
    );

    // A subdomain uses its parent's name servers; other accounts' domains are not there.
    let (status, body_) = e
        .call(
            Some(&a),
            "POST",
            &format!("{CLIENT}/{}/dns/check", blog["id"].as_str().unwrap()),
            None,
            true,
        )
        .await;
    assert_eq!((status, code(&body_)), (StatusCode::CONFLICT, "no_zone"));
    assert_eq!(
        e.call(Some(&b), "POST", &check, None, true).await.0,
        StatusCode::NOT_FOUND
    );
    // Administrators may check any domain; plain admins may not.
    let plain = e
        .sign_in(account(&pool, "plainadmin", &["admin"]).await)
        .await;
    e.resolver.answer(
        "example.com",
        Ok(vec!["ns1.panel.net.".into(), "ns2.panel.net.".into()]),
    );
    sqlx::query("UPDATE dns_zones SET delegation_checked_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    let (status, got) = e
        .call(
            Some(&root),
            "POST",
            &format!("{ADMIN}/{}/dns/check", main["id"].as_str().unwrap()),
            None,
            true,
        )
        .await;
    assert_eq!(
        (status, got["status"].clone()),
        (StatusCode::OK, json!("ok"))
    );
    assert_eq!(
        e.call(
            Some(&plain),
            "GET",
            "/api/v1/admin/dns/nameservers",
            None,
            false
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_certificate_may_be_issued_only_for_active_domains_of_running_accounts(pool: PgPool) {
    const ASK: &str = "/api/v1/public/tls/ask";
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    e.call(
        Some(&a),
        "POST",
        CLIENT,
        Some(json!({"fqdn": "blog.example.com", "kind": "sub", "parent_domain_id": main["id"]})),
        true,
    )
    .await;
    e.call(
        Some(&a),
        "POST",
        CLIENT,
        Some(json!({"fqdn": "example.net", "kind": "alias", "parent_domain_id": main["id"]})),
        true,
    )
    .await;
    let ask = |name: &str| {
        let e = &e;
        let path = format!("{ASK}?domain={name}");
        async move { e.call(None, "GET", &path, None, false).await.0 }
    };

    // No session needed (the web server asks); the domains of the panel get a yes.
    for name in [
        "example.com",
        "blog.example.com",
        "example.net",
        "EXAMPLE.com",
        "example.com.",
    ] {
        assert_eq!(ask(name).await, StatusCode::OK, "{name}");
    }
    // Everything else gets a no: unknown names, parents and neighbours, other endings.
    for name in [
        "unknown.org",
        "www.example.com",
        "example.org",
        "com",
        "a.blog.example.com",
        "xample.com",
    ] {
        assert_eq!(ask(name).await, StatusCode::NOT_FOUND, "{name}");
    }
    // Not a host name at all.
    for name in [
        "",
        "a%20b",
        "http://example.com",
        "example.com/x",
        "*.example.com",
        "1.2.3.4",
    ] {
        assert_eq!(ask(name).await, StatusCode::BAD_REQUEST, "{name:?}");
    }
    assert_eq!(
        e.call(None, "GET", ASK, None, false).await.0,
        StatusCode::BAD_REQUEST,
        "no name given"
    );

    // A suspended domain gets no certificate; a suspended account does (its page is shown over HTTPS).
    sqlx::query(
        "UPDATE domains SET status = 'suspended', suspended_at = now() WHERE fqdn = 'example.net'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(ask("example.net").await, StatusCode::NOT_FOUND);
    assert_eq!(ask("example.com").await, StatusCode::OK);
    sqlx::query("UPDATE tenants SET status = 'suspended' WHERE id = $1")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(ask("example.com").await, StatusCode::OK);
    // One that is being deleted, failed or not set up yet gets none.
    for status in ["deleting", "failed", "provisioning"] {
        let sql = if status == "deleting" {
            "UPDATE tenants SET status = 'deleting', deleted_at = now(), purge_after = now() + interval '7 days' WHERE id = $1"
        } else {
            "UPDATE tenants SET status = $2, deleted_at = NULL, purge_after = NULL WHERE id = $1"
        };
        let mut q = sqlx::query(sql).bind(tenant);
        if status != "deleting" {
            q = q.bind(status);
        }
        q.execute(&pool).await.unwrap();
        assert_eq!(ask("example.com").await, StatusCode::NOT_FOUND, "{status}");
    }
    // The answer carries nothing.
    sqlx::query(
        "UPDATE tenants SET status = 'active', deleted_at = NULL, purge_after = NULL WHERE id = $1",
    )
    .bind(tenant)
    .execute(&pool)
    .await
    .unwrap();
    let res = e
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{ASK}?domain=example.com"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        axum::body::to_bytes(res.into_body(), 1024)
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn an_address_that_asks_too_often_is_told_to_wait(pool: PgPool) {
    let e = env_limited(&pool, 5).await;
    for i in 1..=5 {
        let (status, _) = e
            .call(
                None,
                "GET",
                "/api/v1/public/tls/ask?domain=nothing.example.com",
                None,
                false,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "question {i}");
    }
    let (status, body) = e
        .call(
            None,
            "GET",
            "/api/v1/public/tls/ask?domain=nothing.example.com",
            None,
            false,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::TOO_MANY_REQUESTS, "too_many_requests")
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_domains_certificate_is_shown_to_its_owner_and_domain_events_are_published(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let id = main["id"].as_str().unwrap().to_owned();
    let path = format!("{CLIENT}/{id}/ssl");

    // None yet.
    let (status, none) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(status, StatusCode::OK, "{none}");
    assert_eq!(none["state"], "none");
    assert_eq!(none["issuer"], Value::Null);

    // A node reports one: valid, then ending soon, then ended.
    let put = |days: i64| {
        let (pool, id) = (pool.clone(), id.clone());
        async move {
            sqlx::query(
                "INSERT INTO certificates (domain_id, issuer, not_before, not_after)
                 VALUES ($1, 'R11', now() - interval '30 days', now() + make_interval(days => $2::int))
                 ON CONFLICT (domain_id) DO UPDATE SET not_after = EXCLUDED.not_after, not_before = EXCLUDED.not_before",
            )
            .bind(id.parse::<Uuid>().unwrap())
            .bind(days as i32)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    put(60).await;
    let (_, valid) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(
        (
            valid["state"].clone(),
            valid["kind"].clone(),
            valid["issuer"].clone()
        ),
        (json!("valid"), json!("acme"), json!("R11"))
    );
    assert!(
        (59..=60).contains(&valid["days_left"].as_i64().unwrap()),
        "{valid}"
    );
    assert!(valid["not_after"].is_string());
    put(5).await;
    assert_eq!(
        e.call(Some(&a), "GET", &path, None, false).await.1["state"],
        "expiring"
    );
    put(-2).await;
    let (_, ended) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(ended["state"], "expired");
    assert!(ended["days_left"].as_i64().unwrap() < 0);

    // Someone else's domain is not there; administrators see it.
    assert_eq!(
        e.call(Some(&b), "GET", &path, None, false).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, seen) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ADMIN}/{id}/ssl"),
            None,
            false,
        )
        .await;
    assert_eq!(
        (status, seen["state"].clone()),
        (StatusCode::OK, json!("expired"))
    );
    assert_eq!(
        e.call(
            Some(&root),
            "GET",
            &format!("{ADMIN}/{}/ssl", Uuid::now_v7()),
            None,
            false
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Adding and removing a domain are announced to the other modules.
    let (_, extra) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("second.org")), true)
        .await;
    e.call(
        Some(&a),
        "DELETE",
        &format!("{CLIENT}/{}", extra["id"].as_str().unwrap()),
        None,
        true,
    )
    .await;
    let events: Vec<(String, Value)> =
        sqlx::query_as("SELECT event_type, payload FROM outbox ORDER BY created_at, id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e.0.as_str()).collect();
    assert_eq!(
        kinds,
        ["domain_added", "domain_added", "domain_removed"],
        "{events:?}"
    );
    assert_eq!(events[1].1["name"], "second.org");
    assert_eq!(events[2].1["domain_id"], extra["id"]);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_see_every_domains_certificate_with_filters(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let a = e.sign_in(alice).await;
    let b = e.sign_in(bobby).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    e.call(Some(&a), "POST", CLIENT, Some(domain("second.org")), true)
        .await;
    let (_, other) = e
        .call(Some(&b), "POST", CLIENT, Some(domain("bobby.net")), true)
        .await;
    let put = |id: &Value, days: i32, key: &str, names: &[&str]| {
        let pool = pool.clone();
        let id: Uuid = id["id"].as_str().unwrap().parse().unwrap();
        let (key, names) = (
            key.to_owned(),
            names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(),
        );
        async move {
            sqlx::query(
                "INSERT INTO certificates (domain_id, issuer, not_before, not_after, key_type, names)
                 VALUES ($1, 'R11', now() - interval '30 days', now() + make_interval(days => $2), $3, $4)",
            )
            .bind(id)
            .bind(days)
            .bind(key)
            .bind(names)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    put(&main, 60, "rsa2048", &["example.com", "www.example.com"]).await;
    put(&other, 5, "p256", &["bobby.net"]).await;
    let list = |query: &str| {
        let path = format!("/api/v1/admin/ssl/certificates{query}");
        let e = &e;
        let root = &root;
        async move { e.call(Some(root), "GET", &path, None, false).await }
    };
    let (status, all) = list("").await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["total"], 3);
    let names: Vec<&str> = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["domain"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["bobby.net", "example.com", "second.org"]);
    let first = &all["items"][1];
    assert_eq!(first["username"], "alice");
    assert_eq!(first["domain_kind"], "primary");
    assert_eq!(first["ssl"]["state"], "valid");
    assert_eq!(first["ssl"]["key_type"], "rsa2048");
    assert_eq!(
        first["ssl"]["names"],
        json!(["example.com", "www.example.com"])
    );
    assert_eq!(all["items"][2]["ssl"]["state"], "none");
    assert_eq!(all["items"][2]["ssl"]["names"], json!([]));
    // Filters and paging.
    let only = |v: &Value| -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["domain"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(only(&list("?state=expiring").await.1), ["bobby.net"]);
    assert_eq!(only(&list("?state=none").await.1), ["second.org"]);
    assert_eq!(
        only(&list("?state=valid&kind=acme").await.1),
        ["example.com"]
    );
    assert_eq!(only(&list("?kind=custom").await.1), Vec::<String>::new());
    assert_eq!(only(&list("?q=EXAMPLE").await.1), ["example.com"]);
    let (_, page) = list("?limit=1&offset=1").await;
    assert_eq!(
        (only(&page), page["total"].clone()),
        (vec!["example.com".to_owned()], json!(3))
    );
    for bad in ["?state=old", "?kind=x", "?limit=0", "?limit=201"] {
        assert_eq!(list(bad).await.0, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    // Not for clients.
    assert_eq!(
        e.call(
            Some(&a),
            "GET",
            "/api/v1/admin/ssl/certificates",
            None,
            false
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_renew_install_missing_and_turn_automatic_ssl_off(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let a = e.sign_in(alice).await;
    let b = e.sign_in(bobby).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let id_of = |v: &Value| v["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let main = id_of(
        &e.call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
            .await
            .1,
    );
    let second = id_of(
        &e.call(Some(&a), "POST", CLIENT, Some(domain("second.org")), true)
            .await
            .1,
    );
    let own = id_of(
        &e.call(Some(&b), "POST", CLIENT, Some(domain("bobby.net")), true)
            .await
            .1,
    );
    sqlx::query(
        "INSERT INTO certificates (domain_id, issuer, not_before, not_after)
         VALUES ($1, 'R11', now() - interval '30 days', now() + interval '60 days')",
    )
    .bind(main)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO certificates (domain_id, kind, issuer, not_before, not_after, chain_pem, private_key_enc)
         VALUES ($1, 'custom', 'My CA', now() - interval '1 day', now() + interval '300 days', 'x', '\\x00'::bytea)",
    )
    .bind(own)
    .execute(&pool)
    .await
    .unwrap();
    let renew_ops = || async {
        sqlx::query_scalar::<_, Value>(
            "SELECT payload FROM operations WHERE kind = 'renew_certificates' ORDER BY created_at, id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p["hosts"].clone())
        .collect::<Vec<_>>()
    };
    let unknown = Uuid::now_v7();

    // Renew: one operation for the node; the uploaded one and an unknown id are listed back.
    let (status, done) = e
        .call(
            Some(&root),
            "POST",
            "/api/v1/admin/ssl/renew",
            Some(json!({"domain_ids": [main, own, unknown]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{done}");
    assert_eq!(done["queued"].as_array().unwrap().len(), 1);
    assert_eq!(done["queued"][0]["domains"], 1);
    let reasons: Vec<(String, String)> = done["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["domain"].as_str().unwrap().to_owned(),
                s["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        [
            (String::new(), "not_found".to_owned()),
            ("bobby.net".to_owned(), "custom".to_owned())
        ]
    );
    assert_eq!(renew_ops().await, [json!(["example.com"])]);
    // Install missing: only the active domain without a certificate.
    let (status, done) = e
        .call(
            Some(&root),
            "POST",
            "/api/v1/admin/ssl/install-missing",
            None,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{done}");
    assert_eq!(renew_ops().await[1], json!(["second.org"]));

    // Automatic SSL off: the certificate is forgotten, the routes go out again, renewing skips it.
    let version = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT routes_version FROM tenants t JOIN domains d ON d.tenant_id = t.id WHERE d.id = $1",
        )
        .bind(main)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = version().await;
    let (status, set) = e
        .call(
            Some(&root),
            "PUT",
            "/api/v1/admin/ssl/auto",
            Some(json!({"domain_ids": [main], "enabled": false})),
            true,
        )
        .await;
    assert_eq!(
        (status, set["changed"].clone()),
        (StatusCode::OK, json!(1)),
        "{set}"
    );
    assert!(version().await > before);
    let (_, list) = e
        .call(
            Some(&root),
            "GET",
            "/api/v1/admin/ssl/certificates?q=example",
            None,
            false,
        )
        .await;
    assert_eq!(list["items"][0]["auto_ssl"], false);
    assert_eq!(list["items"][0]["ssl"]["state"], "none");
    let (_, done) = e
        .call(
            Some(&root),
            "POST",
            "/api/v1/admin/ssl/renew",
            Some(json!({"domain_ids": [main]})),
            true,
        )
        .await;
    assert_eq!(done["queued"], json!([]));
    assert_eq!(done["skipped"][0]["reason"], "auto_ssl_off");
    // The same again changes nothing; back on.
    let (_, set) = e
        .call(
            Some(&root),
            "PUT",
            "/api/v1/admin/ssl/auto",
            Some(json!({"domain_ids": [main], "enabled": false})),
            true,
        )
        .await;
    assert_eq!(set["changed"], 0);
    let (_, set) = e
        .call(
            Some(&root),
            "PUT",
            "/api/v1/admin/ssl/auto",
            Some(json!({"domain_ids": [main, second], "enabled": true})),
            true,
        )
        .await;
    assert_eq!(set["changed"], 1);
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_logs WHERE action LIKE 'ssl.%' ORDER BY at, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        audited,
        [
            "ssl.renew_requested",
            "ssl.install_missing",
            "ssl.auto_ssl_changed",
            "ssl.renew_requested",
            "ssl.auto_ssl_changed"
        ]
    );
    // Bad requests; not for clients.
    for body in [
        json!({"domain_ids": []}),
        json!({"domain_ids": [main], "x": 1}),
    ] {
        let status = e
            .call(
                Some(&root),
                "POST",
                "/api/v1/admin/ssl/renew",
                Some(body),
                true,
            )
            .await
            .0;
        assert!(status.is_client_error(), "{status}");
    }
    assert_eq!(
        e.call(
            Some(&a),
            "POST",
            "/api/v1/admin/ssl/renew",
            Some(json!({"domain_ids": [main]})),
            true
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

/// A CA, then a leaf for `names` signed by it: `(chain pem, key pem)`.
fn make_certificate(names: &[&str], from_days: i64, to_days: i64) -> (String, String) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Test CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_pem = ca_params.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(ca_params, ca_key);
    let mut params =
        CertificateParams::new(names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>()).unwrap();
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now + time::Duration::days(from_days);
    params.not_after = now + time::Duration::days(to_days);
    let key = KeyPair::generate().unwrap();
    let leaf = params.signed_by(&key, &issuer).unwrap().pem();
    (format!("{leaf}{ca_pem}"), key.serialize_pem())
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn an_uploaded_certificate_is_checked_kept_sealed_and_never_given_back(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let id = main["id"].as_str().unwrap().to_owned();
    let path = format!("{CLIENT}/{id}/ssl/custom");
    let put = |cert: &str, key: &str| {
        let (e, a, path) = (&e, &a, path.clone());
        let body = json!({"certificate": cert, "private_key": key});
        async move { e.call(Some(a), "PUT", &path, Some(body), true).await }
    };

    // A good upload: shown as a custom certificate, with its issuer and days.
    let (chain, key) = make_certificate(&["example.com", "www.example.com"], -1, 90);
    let (status, shown) = put(&chain, &key).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        (
            shown["state"].clone(),
            shown["kind"].clone(),
            shown["issuer"].clone()
        ),
        (json!("valid"), json!("custom"), json!("Test CA"))
    );
    assert!((89..=90).contains(&shown["days_left"].as_i64().unwrap()));
    // The key is stored sealed: not readable from the table, and the answer never holds it.
    let (stored, sealed): (String, Vec<u8>) =
        sqlx::query_as("SELECT chain_pem, private_key_enc FROM certificates")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(stored.contains("BEGIN CERTIFICATE") && !stored.contains("PRIVATE"));
    assert!(
        !String::from_utf8_lossy(&sealed).contains("PRIVATE"),
        "sealed"
    );
    assert!(!shown.to_string().contains("PRIVATE") && !shown.to_string().contains("BEGIN"));
    let (_, got) = e
        .call(Some(&a), "GET", &format!("{CLIENT}/{id}/ssl"), None, false)
        .await;
    assert!(!got.to_string().contains("PRIVATE"));
    // It can be opened with the panel's key and the domain, and not with another domain.
    let master = builtpanel_auth_core::secretbox::MasterKey::from_bytes(&[7u8; 32]);
    let ctx = format!("certificate-key:{id}");
    let opened = master.open(ctx.as_bytes(), &sealed).unwrap();
    assert!(
        String::from_utf8(opened)
            .unwrap()
            .contains("BEGIN PRIVATE KEY")
    );
    assert!(
        master
            .open(
                format!("certificate-key:{}", Uuid::now_v7()).as_bytes(),
                &sealed
            )
            .is_err()
    );

    // The roadmap's case: a key that is not the certificate's is a 422 naming the key.
    let (_, other_key) = make_certificate(&["example.com"], -1, 90);
    let (status, body) = put(&chain, &other_key).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        (
            body["errors"][0]["field"].clone(),
            body["errors"][0]["code"].clone()
        ),
        (json!("private_key"), json!("key_mismatch"))
    );
    assert!(!body.to_string().contains("PRIVATE"));

    // Other mistakes, each with its field and code.
    let (elsewhere, elsewhere_key) = make_certificate(&["other.org"], -1, 90);
    let (old, old_key) = make_certificate(&["example.com"], -90, -1);
    let (future, future_key) = make_certificate(&["example.com"], 3, 90);
    for (cert, k, field, want) in [
        (
            elsewhere.as_str(),
            elsewhere_key.as_str(),
            "certificate",
            "name_mismatch",
        ),
        (
            old.as_str(),
            old_key.as_str(),
            "certificate",
            "certificate_expired",
        ),
        (
            future.as_str(),
            future_key.as_str(),
            "certificate",
            "certificate_not_yet_valid",
        ),
        ("hello", key.as_str(), "certificate", "invalid_certificate"),
        (
            chain.as_str(),
            "not a key",
            "private_key",
            "invalid_private_key",
        ),
        (
            chain.as_str(),
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
            "private_key",
            "key_encrypted",
        ),
    ] {
        let (status, body) = put(cert, k).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{want}: {body}");
        assert_eq!(
            (
                body["errors"][0]["field"].clone(),
                body["errors"][0]["code"].clone()
            ),
            (json!(field), json!(want)),
            "{body}"
        );
    }
    // Nothing changed by the refused ones.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM certificates WHERE kind = 'custom'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);

    // A node's report never replaces it; someone else cannot touch it.
    assert_eq!(
        e.call(
            Some(&b),
            "PUT",
            &path,
            Some(json!({"certificate": chain, "private_key": key})),
            true
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(Some(&b), "DELETE", &path, None, true).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, seen) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ADMIN}/{id}/ssl"),
            None,
            false,
        )
        .await;
    assert_eq!(
        (status, seen["kind"].clone()),
        (StatusCode::OK, json!("custom"))
    );

    // Removing gives the domain back to the web server's own certificates.
    assert_eq!(
        e.call(Some(&a), "DELETE", &path, None, true).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(Some(&a), "DELETE", &path, None, true).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(Some(&a), "GET", &format!("{CLIENT}/{id}/ssl"), None, false)
            .await
            .1["state"],
        "none"
    );

    // Administrators may upload for any domain; the plan must allow it for clients.
    let (status, _) = e
        .call(
            Some(&root),
            "PUT",
            &format!("{ADMIN}/{id}/ssl/custom"),
            Some(json!({"certificate": chain, "private_key": key})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let set: Uuid = sqlx::query_scalar(
        "INSERT INTO feature_sets (name, features) VALUES ('nocustom', '{domains}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE plans SET feature_set_id = $1 WHERE is_default")
        .bind(set)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = put(&chain, &key).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );

    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT action FROM audit_logs WHERE action LIKE 'ssl.%' ORDER BY action",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(actions, ["ssl.custom_removed", "ssl.custom_uploaded"]);
    let logged: Vec<Value> =
        sqlx::query_scalar("SELECT metadata FROM audit_logs WHERE action LIKE 'ssl.%'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        logged.iter().all(|m| !m.to_string().contains("PRIVATE")),
        "the log never holds key material"
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn force_https_and_hsts_are_per_domain_and_hsts_needs_force_https(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (_, other) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("other.org")), true)
        .await;
    let path = format!("{CLIENT}/{}", main["id"].as_str().unwrap());
    assert_eq!(
        (main["force_https"].clone(), main["hsts"].clone()),
        (json!(false), json!(false)),
        "off until asked for"
    );
    let patch = |body: Value| {
        let (e, a, path) = (&e, &a, path.clone());
        async move { e.call(Some(a), "PATCH", &path, Some(body), true).await }
    };
    let version = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT routes_version FROM tenants WHERE id = $1")
                .bind(tenant)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };

    // HSTS alone would lock visitors out of a site that still answers on plain HTTP.
    let (status, body) = patch(json!({"hsts": true})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        (
            body["errors"][0]["field"].clone(),
            body["errors"][0]["code"].clone()
        ),
        (json!("hsts"), json!("hsts_requires_https"))
    );
    let before = version().await;
    let (status, on) = patch(json!({"force_https": true})).await;
    assert_eq!(status, StatusCode::OK, "{on}");
    assert_eq!(
        (on["force_https"].clone(), on["hsts"].clone()),
        (json!(true), json!(false))
    );
    assert!(
        version().await > before,
        "a change reaches the web server through the route sync"
    );
    let (status, both) = patch(json!({"hsts": true})).await;
    assert_eq!(
        (status, both["hsts"].clone()),
        (StatusCode::OK, json!(true))
    );
    // Forced HTTPS cannot be turned off under HSTS; both together can.
    let (status, body) = patch(json!({"force_https": false})).await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!("hsts_requires_https")
        )
    );
    let still = version().await;
    let (status, off) = patch(json!({"force_https": false, "hsts": false})).await;
    assert_eq!(
        (status, off["force_https"].clone(), off["hsts"].clone()),
        (StatusCode::OK, json!(false), json!(false))
    );
    assert!(version().await > still);
    // Setting what is already so changes nothing; with a document root too, both are applied.
    let same = version().await;
    assert_eq!(patch(json!({"force_https": false})).await.0, StatusCode::OK);
    assert_eq!(version().await, same, "nothing changed, nothing to send");
    let (status, mixed) =
        patch(json!({"docroot": "site", "force_https": true, "hsts": true})).await;
    assert_eq!(status, StatusCode::OK, "{mixed}");
    assert_eq!(
        (
            mixed["docroot"].clone(),
            mixed["force_https"].clone(),
            mixed["hsts"].clone()
        ),
        (json!("site"), json!(true), json!(true))
    );
    assert_eq!(patch(json!({})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        patch(json!({"force_https": "yes"})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // One domain's settings are not another's, nor another account's.
    let (_, listed) = e
        .call(
            Some(&a),
            "GET",
            &format!("{CLIENT}/{}", other["id"].as_str().unwrap()),
            None,
            false,
        )
        .await;
    assert_eq!(
        (listed["force_https"].clone(), listed["hsts"].clone()),
        (json!(false), json!(false))
    );
    assert_eq!(
        e.call(
            Some(&b),
            "PATCH",
            &path,
            Some(json!({"force_https": false})),
            true
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let actions: Vec<String> =
        sqlx::query_scalar("SELECT action FROM audit_logs WHERE action = 'domain.https_changed'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(actions.len(), 4, "on, hsts on, both off, both on");
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_domains_rate_limit_and_headers_are_checked_kept_and_need_the_feature(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let path = format!("{CLIENT}/{}/policy", main["id"].as_str().unwrap());
    let put = |body: Value| {
        let (e, a, path) = (&e, &a, path.clone());
        async move { e.call(Some(a), "PUT", &path, Some(body), true).await }
    };
    let version = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT routes_version FROM tenants WHERE id = $1")
                .bind(tenant)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };

    // Reading is open; an empty policy is what a new domain has.
    let (status, empty) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty, json!({"rate_limit_per_second": null, "headers": []}));
    // Changing needs the feature in the plan.
    sqlx::query(
        "UPDATE feature_sets SET all_features = false, features = ARRAY['domains']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = put(json!({"rate_limit_per_second": 10, "headers": []})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
    sqlx::query(
        "UPDATE feature_sets SET features = ARRAY['domains', 'web_policy']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let before = version().await;
    let good = json!({
        "rate_limit_per_second": 20,
        "headers": [{"name": "X-Frame-Options", "value": "SAMEORIGIN"}]
    });
    let (status, saved) = put(good.clone()).await;
    assert_eq!((status, &saved), (StatusCode::OK, &good), "{saved}");
    assert!(
        version().await > before,
        "the web server gets it with the next sync"
    );
    let (_, read) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(read, good);

    // What could break the file or the site is refused, with the field named.
    for (body, field, why) in [
        (
            json!({"rate_limit_per_second": 0, "headers": []}),
            "rate_limit_per_second",
            "invalid_rate_limit",
        ),
        (
            json!({"rate_limit_per_second": 5000, "headers": []}),
            "rate_limit_per_second",
            "invalid_rate_limit",
        ),
        (
            json!({"rate_limit_per_second": null, "headers": [{"name": "Strict-Transport-Security", "value": "x"}]}),
            "headers",
            "reserved_header",
        ),
        (
            json!({"rate_limit_per_second": null, "headers": [{"name": "X-A", "value": "a\"; deny all; \""}]}),
            "headers",
            "invalid_header_value",
        ),
        (
            json!({"rate_limit_per_second": null, "headers": [{"name": "X A", "value": "x"}]}),
            "headers",
            "invalid_header_name",
        ),
    ] {
        let (status, body) = put(body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            (
                body["errors"][0]["field"].clone(),
                body["errors"][0]["code"].clone()
            ),
            (json!(field), json!(why))
        );
    }
    assert_eq!(
        put(json!({"rate_limit_per_second": 5, "unknown": 1}))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (_, read) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(read, good, "a refused change leaves the policy as it was");

    // Not another account's.
    assert_eq!(
        e.call(Some(&b), "GET", &path, None, false).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(Some(&b), "PUT", &path, Some(good.clone()), true)
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // An empty policy removes it.
    let (status, cleared) = put(json!({"rate_limit_per_second": null, "headers": []})).await;
    assert_eq!((status, cleared), (StatusCode::OK, empty));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM domain_policies")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    let actions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_logs WHERE action = 'domain.policy_changed'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(actions, 2);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn an_owner_sees_its_web_server_file_and_adds_only_allowed_directives(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (_, alias) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "example.net", "kind": "alias", "parent_domain_id": main["id"]})),
            true,
        )
        .await;
    let path = format!("{CLIENT}/{}/vhost", main["id"].as_str().unwrap());
    let alias_path = format!("{CLIENT}/{}/vhost", alias["id"].as_str().unwrap());
    let put = |path: String, text: &str| {
        let (e, a) = (&e, &a);
        let body = json!({ "custom_block": text });
        async move { e.call(Some(a), "PUT", &path, Some(body), true).await }
    };

    // Without the feature the page is closed, reading too.
    sqlx::query(
        "UPDATE feature_sets SET all_features = false, features = ARRAY['domains']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
    assert_eq!(
        put(path.clone(), "return 200 x;").await.0,
        StatusCode::FORBIDDEN
    );
    sqlx::query(
        "UPDATE feature_sets SET features = ARRAY['domains', 'edit_vhost']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();

    // The file the site runs on, with the alias in its server_name.
    let (status, view) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let config = view["config"].as_str().unwrap();
    assert!(
        config.contains("server_name example.com example.net;"),
        "{config}"
    );
    assert!(
        config.contains("fastcgi_pass bp-alice-php:9000;"),
        "{config}"
    );
    assert_eq!(view["custom_block"], "");
    assert_eq!(view["max_custom_bytes"], 8192);
    // An alias shows its domain's file and has none of its own to change.
    let (_, via_alias) = e.call(Some(&a), "GET", &alias_path, None, false).await;
    assert_eq!(via_alias["config"], view["config"]);
    let (status, body) = put(alias_path.clone(), "return 200 x;").await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("alias_has_no_file"))
    );

    // An allowed block is saved, shown in the file, and makes the tenant out of date.
    let before: i64 = sqlx::query_scalar("SELECT routes_version FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    let block = "location /old { return 301 /new; }\nclient_max_body_size 64m;";
    let (status, saved) = put(path.clone(), block).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["custom_block"], block);
    assert!(
        saved["config"]
            .as_str()
            .unwrap()
            .contains("    location /old { return 301 /new; }\n    client_max_body_size 64m;\n")
    );
    let after: i64 = sqlx::query_scalar("SELECT routes_version FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(after > before);

    // What is not allowed is refused, naming the directive; the block stays as it was.
    for (text, why, mention) in [
        ("alias /etc/;", "forbidden_directive", "alias"),
        (
            "location / { proxy_pass http://10.0.2.2:5432; }",
            "forbidden_directive",
            "proxy_pass",
        ),
        ("include /etc/passwd;", "forbidden_directive", "include"),
        (
            "add_header Strict-Transport-Security \"x\";",
            "reserved_header",
            "Strict-Transport-Security",
        ),
        (
            "add_header X \"a#\"; root /;",
            "forbidden_directive",
            "root",
        ),
        ("return 200 \"open", "template_syntax", ""),
    ] {
        let (status, body) = put(path.clone(), text).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{text}: {body}");
        assert_eq!(body["errors"][0]["field"], "custom_block");
        assert_eq!(body["errors"][0]["code"], why, "{text}");
        assert!(
            body["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains(mention),
            "{body}"
        );
    }
    let (_, kept) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(kept["custom_block"], block);

    // Not another account's.
    assert_eq!(
        e.call(Some(&b), "GET", &path, None, false).await.0,
        StatusCode::NOT_FOUND
    );
    // An empty text removes it; the file is the plain one again.
    let (status, cleared) = put(path.clone(), "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["custom_block"], "");
    assert!(!cleared["config"].as_str().unwrap().contains("/old"));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM domain_custom_blocks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    // The audit log notes the change and never the text.
    let logged: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT metadata FROM audit_logs WHERE action = 'domain.vhost_changed' ORDER BY at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(logged.len(), 2);
    assert!(!logged.iter().any(|m| m.to_string().contains("/old")));
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_keep_versions_of_the_web_server_templates_and_apply_them(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let plain = e
        .sign_in(account(&pool, "plainadmin", &["admin"]).await)
        .await;
    const T: &str = "/api/v1/admin/vhost-templates";

    // Only administrators with the permission.
    let (status, b) = e.call(Some(&plain), "GET", T, None, false).await;
    assert_eq!(
        (status, code(&b)),
        (StatusCode::FORBIDDEN, "permission_denied")
    );
    assert_eq!(
        e.call(Some(&a), "GET", T, None, false).await.0,
        StatusCode::FORBIDDEN
    );

    let (status, list) = e.call(Some(&root), "GET", T, None, false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["name"], "Default");
    assert_eq!(
        (
            list["items"][0]["is_default"].clone(),
            list["items"][0]["version"].clone()
        ),
        (json!(true), json!(1))
    );
    let default_id = list["items"][0]["id"].as_str().unwrap().to_owned();
    let (_, full) = e
        .call(
            Some(&root),
            "GET",
            &format!("{T}/{default_id}"),
            None,
            false,
        )
        .await;
    assert_eq!(
        full["body"],
        builtpanel_domain::vhost::DEFAULT_NGINX_TEMPLATE
    );

    // Bad texts are refused with the reason; nothing is saved.
    for (body, why) in [
        ("server { root {{docroot}}; }", "missing_variable"),
        (
            "server { server_name {{server_names}}; root {{docroot}}; alias /etc; }",
            "forbidden_directive",
        ),
        (
            "server { server_name {{server_names}}; root {{docroot}}; {{nope}} }",
            "unknown_variable",
        ),
        (
            "server { server_name {{server_names}}; root {{docroot}}; ",
            "template_braces",
        ),
    ] {
        let (status, resp) = e
            .call(
                Some(&root),
                "POST",
                T,
                Some(json!({"name": "bad", "body": body})),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {resp}");
        assert_eq!(resp["errors"][0]["field"], "body");
        assert_eq!(resp["errors"][0]["code"], why);
    }
    let (status, resp) = e
        .call(Some(&root), "POST", T, Some(json!({"name": "../x", "body": "server { server_name {{server_names}}; root {{docroot}}; }"})), true)
        .await;
    assert_eq!(
        (status, resp["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_name"))
    );

    // A new template, a second version, and the history.
    let v1 =
        "server {\n    listen 8080;\n    server_name {{server_names}};\n    root {{docroot}};\n}\n";
    let (status, created) = e
        .call(
            Some(&root),
            "POST",
            T,
            Some(json!({"name": "Plain", "body": v1})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        (created["version"].clone(), created["is_default"].clone()),
        (json!(1), json!(false))
    );
    let id = created["id"].as_str().unwrap().to_owned();
    let (status, taken) = e
        .call(
            Some(&root),
            "POST",
            T,
            Some(json!({"name": "Plain", "body": v1})),
            true,
        )
        .await;
    assert_eq!(
        (status, code(&taken)),
        (StatusCode::CONFLICT, "template_name_taken")
    );
    let v2 = format!("{v1}# second\n");
    let (status, saved) = e
        .call(
            Some(&root),
            "PUT",
            &format!("{T}/{id}"),
            Some(json!({"name": "Plain", "body": v2})),
            true,
        )
        .await;
    assert_eq!(
        (status, saved["version"].clone()),
        (StatusCode::OK, json!(2)),
        "{saved}"
    );
    // Saving the same text again is not a new version.
    let (_, same) = e
        .call(
            Some(&root),
            "PUT",
            &format!("{T}/{id}"),
            Some(json!({"name": "Plain", "body": v2})),
            true,
        )
        .await;
    assert_eq!(same["version"], 2);
    let (_, hist) = e
        .call(
            Some(&root),
            "GET",
            &format!("{T}/{id}/versions"),
            None,
            false,
        )
        .await;
    let items = hist["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        (items[0]["version"].clone(), items[1]["version"].clone()),
        (json!(2), json!(1))
    );
    assert_eq!(items[1]["body"], v1);
    assert_eq!(items[0]["body"], v2);

    // Preview fills the sample site in without saving.
    let (status, shown) = e
        .call(
            Some(&root),
            "POST",
            &format!("{T}/preview"),
            Some(json!({"body": builtpanel_domain::vhost::DEFAULT_NGINX_TEMPLATE})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let text = shown["rendered"].as_str().unwrap();
    assert!(
        text.contains("server_name example.com www.example.com;"),
        "{text}"
    );
    assert!(
        text.contains("add_header X-Example \"preview\" always;"),
        "{text}"
    );
    assert!(
        text.contains("location /old { return 301 /new; }"),
        "{text}"
    );
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            &format!("{T}/preview"),
            Some(json!({"body": "nonsense"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // The default cannot be removed; another can become the default; then the old one can go.
    let (status, resp) = e
        .call(
            Some(&root),
            "DELETE",
            &format!("{T}/{default_id}"),
            None,
            true,
        )
        .await;
    assert_eq!(
        (status, code(&resp)),
        (StatusCode::CONFLICT, "template_is_default")
    );
    let (status, now) = e
        .call(
            Some(&root),
            "POST",
            &format!("{T}/{id}/default"),
            None,
            true,
        )
        .await;
    assert_eq!(
        (status, now["is_default"].clone()),
        (StatusCode::OK, json!(true))
    );
    let (_, list) = e.call(Some(&root), "GET", T, None, false).await;
    let defaults = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["is_default"] == true)
        .count();
    assert_eq!(defaults, 1);
    assert_eq!(
        e.call(
            Some(&root),
            "DELETE",
            &format!("{T}/{default_id}"),
            None,
            true
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(
            Some(&root),
            "GET",
            &format!("{T}/{default_id}"),
            None,
            false
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // The sites that exist are untouched until the templates are applied.
    let before: i64 = sqlx::query_scalar("SELECT routes_version FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    let (status, applied) = e
        .call(Some(&root), "POST", &format!("{T}/apply"), None, true)
        .await;
    assert_eq!(
        (status, applied["tenants"].clone()),
        (StatusCode::ACCEPTED, json!(1))
    );
    let after: i64 = sqlx::query_scalar("SELECT routes_version FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(after > before);
    assert_eq!(
        e.call(Some(&plain), "POST", &format!("{T}/apply"), None, true)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_logs WHERE action LIKE 'admin.vhost_template%' ORDER BY at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "admin.vhost_template_created",
            "admin.vhost_template_updated",
            "admin.vhost_template_updated",
            "admin.vhost_template_default",
            "admin.vhost_template_deleted",
            "admin.vhost_templates_applied"
        ]
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn an_account_and_its_domains_choose_php_versions_within_what_is_on_offer(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let mut domains = Vec::new();
    for name in ["one.com", "two.com", "three.com", "four.com", "five.com"] {
        let (status, d) = e
            .call(Some(&a), "POST", CLIENT, Some(domain(name)), true)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{d}");
        domains.push(d["id"].as_str().unwrap().to_owned());
    }
    let (_, alias) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "alias.org", "kind": "alias", "parent_domain_id": domains[0]})),
            true,
        )
        .await;
    const PHP: &str = "/api/v1/client/php";
    let state = || {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, i64, i64)>(
                "SELECT php_version, php_state_version, php_applied_version FROM tenants WHERE id = $1",
            )
            .bind(tenant)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    // Reading is open: the versions on offer, the account's, each domain's.
    let (status, view) = e.call(Some(&a), "GET", PHP, None, false).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["available"], json!(["8.4", "8.5", "8.3", "8.2"]));
    assert_eq!(view["account_version"], "8.4");
    assert_eq!(view["applied"], true);
    let listed = view["domains"].as_array().unwrap();
    assert_eq!(
        listed.len(),
        5,
        "aliases follow their domain and are not listed"
    );
    assert!(
        listed
            .iter()
            .all(|d| d["php_version"].is_null() && d["effective_version"] == "8.4")
    );

    // Choosing needs the feature.
    sqlx::query(
        "UPDATE feature_sets SET all_features = false, features = ARRAY['domains']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = e
        .call(Some(&a), "PUT", PHP, Some(json!({"version": "8.3"})), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
    sqlx::query(
        "UPDATE feature_sets SET features = ARRAY['domains', 'php_version']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();

    // The account moves to 8.3: the state goes up so the node is asked.
    let before = state().await;
    let (status, moved) = e
        .call(Some(&a), "PUT", PHP, Some(json!({"version": "8.3"})), true)
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(
        (moved["account_version"].clone(), moved["applied"].clone()),
        (json!("8.3"), json!(false))
    );
    let after = state().await;
    assert_eq!(after.0, "8.3");
    assert!(after.1 > before.1 && after.2 == before.2);
    // The same again changes nothing.
    e.call(Some(&a), "PUT", PHP, Some(json!({"version": "8.3"})), true)
        .await;
    assert_eq!(state().await, after);
    // Unknown, old, malformed or missing versions are refused.
    for (body, why) in [
        (json!({"version": "7.4"}), "unavailable_version"),
        (json!({"version": "8.9"}), "unavailable_version"),
        (json!({"version": "8.4; rm"}), "unavailable_version"),
        (json!({"version": null}), "version_required"),
    ] {
        let (status, resp) = e.call(Some(&a), "PUT", PHP, Some(body.clone()), true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {resp}");
        assert_eq!(resp["errors"][0]["code"], why);
    }
    assert_eq!(state().await.0, "8.3");

    // A domain asks for another version; one that asks for the account's own is not extra.
    let dpath = |i: usize| format!("{CLIENT}/{}/php", domains[i]);
    let (status, v) = e
        .call(
            Some(&a),
            "PUT",
            &dpath(0),
            Some(json!({"version": "8.2"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let one = v["domains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["fqdn"] == "one.com")
        .unwrap()
        .clone();
    assert_eq!(
        (one["php_version"].clone(), one["effective_version"].clone()),
        (json!("8.2"), json!("8.2"))
    );
    assert_eq!(
        sqlx::query_scalar::<_, Vec<String>>(
            "SELECT array_agg(php_version) FROM domains WHERE php_version IS NOT NULL"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        ["8.2"]
    );
    let extra = builtpanel_database::php::extra_versions(&pool, tenant)
        .await
        .unwrap();
    assert_eq!(extra, ["8.2"]);
    e.call(
        Some(&a),
        "PUT",
        &dpath(1),
        Some(json!({"version": "8.3"})),
        true,
    )
    .await;
    assert_eq!(
        builtpanel_database::php::extra_versions(&pool, tenant)
            .await
            .unwrap(),
        ["8.2"],
        "the account's own version is not an extra"
    );
    // At most three extra versions run beside the account's.
    for (i, v) in [(2, "8.4"), (3, "8.5")] {
        let (status, _) = e
            .call(
                Some(&a),
                "PUT",
                &dpath(i),
                Some(json!({"version": v})),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, body) = e
        .call(
            Some(&a),
            "PUT",
            &dpath(4),
            Some(json!({"version": "8.1"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Aliases follow their domain.
    let (status, body) = e
        .call(
            Some(&a),
            "PUT",
            &format!("{CLIENT}/{}/php", alias["id"].as_str().unwrap()),
            Some(json!({"version": "8.4"})),
            true,
        )
        .await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!("alias_follows_domain")
        )
    );
    // Back to the account's own.
    let (status, back) = e
        .call(
            Some(&a),
            "PUT",
            &dpath(0),
            Some(json!({"version": null})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{back}");
    assert_eq!(
        builtpanel_database::php::extra_versions(&pool, tenant)
            .await
            .unwrap(),
        ["8.4", "8.5"]
    );

    // The administrator narrows what is on offer; the account keeps what it runs.
    let mut tx = pool.begin().await.unwrap();
    builtpanel_settings::set(
        &e.settings,
        &mut tx,
        "domains",
        Scope::Global,
        json!({"php_versions": "8.3 8.2"}).as_object().unwrap(),
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (_, view) = e.call(Some(&a), "GET", PHP, None, false).await;
    assert_eq!(view["available"], json!(["8.3", "8.2"]));
    let (status, _) = e
        .call(Some(&a), "PUT", PHP, Some(json!({"version": "8.5"})), true)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // The administrator can set a domain's version for the account.
    let (status, v) = e
        .call(
            Some(&root),
            "PUT",
            &format!("/api/v1/admin/domains/{}/php", domains[4]),
            Some(json!({"version": "8.2"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (status, v) = e
        .call(
            Some(&root),
            "GET",
            &format!("/api/v1/admin/domains/{}/php", domains[4]),
            None,
            false,
        )
        .await;
    assert_eq!(
        (status, v["account_version"].clone()),
        (StatusCode::OK, json!("8.3"))
    );

    // Not another account's.
    assert_eq!(
        e.call(
            Some(&b),
            "PUT",
            &dpath(0),
            Some(json!({"version": "8.3"})),
            true
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (_, theirs) = e.call(Some(&b), "GET", PHP, None, false).await;
    assert_eq!(theirs["domains"], json!([]));
    let actions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_logs WHERE action IN ('php.version_changed', 'domain.php_changed')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(actions >= 6, "{actions}");
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn php_options_are_checked_against_the_list_and_the_plans_ceilings(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, btenant) = client(&pool, "bobby", 10_001).await;
    let a = e.sign_in(alice).await;
    let b = e.sign_in(bobby).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    const S: &str = "/api/v1/client/php/settings";
    let put = |values: Value| {
        let (e, a) = (&e, &a);
        async move {
            e.call(Some(a), "PUT", S, Some(json!({ "values": values })), true)
                .await
        }
    };
    let version = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT routes_version FROM tenants WHERE id = $1")
                .bind(tenant)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };

    // Reading is open: the options, what was chosen (nothing yet), the ceilings.
    let (status, view) = e.call(Some(&a), "GET", S, None, false).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["values"], json!({}));
    assert_eq!(
        view["plan_limits"],
        json!({"memory_limit_mb": 256, "upload_max_mb": 64, "max_execution_time": 300})
    );
    let keys: Vec<&str> = view["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["key"].as_str().unwrap())
        .collect();
    assert!(keys.contains(&"memory_limit") && keys.contains(&"date.timezone"));
    assert!(!keys.contains(&"disable_functions") && !keys.contains(&"open_basedir"));
    let level = view["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "error_reporting")
        .unwrap();
    assert_eq!(level["kind"], "choice");
    assert_eq!(level["choices"][0], "E_ALL");

    // Changing needs the feature.
    sqlx::query(
        "UPDATE feature_sets SET all_features = false, features = ARRAY['domains']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = put(json!({"memory_limit": "64M"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
    sqlx::query(
        "UPDATE feature_sets SET features = ARRAY['domains', 'php_ini']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Saved in a normal form; the account is made out of date so the node is told.
    let before = version().await;
    let (status, saved) = put(json!({
        "memory_limit": "128m", "upload_max_filesize": "20M", "post_max_size": "24M",
        "max_execution_time": 90, "display_errors": true, "date.timezone": "Asia/Dhaka"
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["values"],
        json!({
            "memory_limit": "128M", "upload_max_filesize": "20M", "post_max_size": "24M",
            "max_execution_time": "90", "display_errors": "On", "date.timezone": "Asia/Dhaka"
        })
    );
    assert!(version().await > before);
    // The same again changes nothing and is not audited twice.
    let same = version().await;
    put(json!({
        "memory_limit": "128M", "upload_max_filesize": "20M", "post_max_size": "24M",
        "max_execution_time": 90, "display_errors": true, "date.timezone": "Asia/Dhaka"
    }))
    .await;
    assert_eq!(version().await, same);

    // Refusals name the option; the choice stays as it was.
    for (values, code_, mention) in [
        (
            json!({"disable_functions": ""}),
            "unknown_option",
            "disable_functions",
        ),
        (
            json!({"memory_limit": "512M"}),
            "above_plan_limit",
            "memory_limit",
        ),
        (
            json!({"upload_max_filesize": "100M"}),
            "above_plan_limit",
            "upload_max_filesize",
        ),
        (
            json!({"max_execution_time": 301}),
            "above_plan_limit",
            "max_execution_time",
        ),
        (json!({"memory_limit": 64}), "invalid_value", "memory_limit"),
        (
            json!({"display_errors": "yes"}),
            "invalid_value",
            "display_errors",
        ),
        (
            json!({"max_input_vars": 5}),
            "invalid_value",
            "max_input_vars",
        ),
        (
            json!({"upload_max_filesize": "40M", "post_max_size": "20M"}),
            "post_smaller_than_upload",
            "post_max_size",
        ),
        (
            json!({"date.timezone": "Asia/Dhaka\nauto_prepend_file=/x"}),
            "invalid_value",
            "date.timezone",
        ),
    ] {
        let (status, body) = put(values.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{values}: {body}");
        assert_eq!(body["errors"][0]["field"], "values");
        assert_eq!(body["errors"][0]["code"], code_, "{values}");
        assert!(
            body["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains(mention),
            "{body}"
        );
    }
    assert_eq!(
        e.call(
            Some(&a),
            "PUT",
            S,
            Some(json!({"values": {}, "extra": 1})),
            true
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (_, kept) = e.call(Some(&a), "GET", S, None, false).await;
    assert_eq!(kept["values"], saved["values"]);

    // A plan with bigger ceilings allows more; the choice is then within them.
    let plan: Uuid = sqlx::query_scalar("SELECT plan_id FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE plans SET limits = '{\"php_memory_limit_mb\": 1024, \"php_upload_max_mb\": -1}' WHERE id = $1")
        .bind(plan)
        .execute(&pool)
        .await
        .unwrap();
    let (status, big) =
        put(json!({"memory_limit": "1G", "upload_max_filesize": "500M", "post_max_size": "512M"}))
            .await;
    assert_eq!(status, StatusCode::OK, "{big}");
    assert_eq!(big["plan_limits"]["memory_limit_mb"], 1024);
    assert_eq!(big["plan_limits"]["upload_max_mb"], 1024);

    // An empty object puts every option back to its default.
    let (status, reset) = put(json!({})).await;
    assert_eq!(
        (status, reset["values"].clone()),
        (StatusCode::OK, json!({}))
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM php_settings WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);

    // Not another account's; the administrator can see and change an account's.
    let (_, theirs) = e.call(Some(&b), "GET", S, None, false).await;
    assert_eq!(theirs["values"], json!({}));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM php_settings WHERE tenant_id = $1")
        .bind(btenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let admin = format!(
        "/api/v1/admin/domains/{}/php/settings",
        main["id"].as_str().unwrap()
    );
    let (status, v) = e
        .call(
            Some(&root),
            "PUT",
            &admin,
            Some(json!({"values": {"max_input_vars": 3000}})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (_, v) = e.call(Some(&root), "GET", &admin, None, false).await;
    assert_eq!(v["values"], json!({"max_input_vars": "3000"}));
    let logged: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE action = 'php.settings_changed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        logged, 4,
        "saved, saved bigger, reset, and the administrator's"
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn an_account_may_restart_its_services_three_times_a_minute(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    const R: &str = "/api/v1/client/services";
    let (status, body) = e
        .call(Some(&a), "POST", &format!("{R}/mail/restart"), None, true)
        .await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("unknown_service"))
    );
    for service in ["web", "php", "web"] {
        let (status, body) = e
            .call(
                Some(&a),
                "POST",
                &format!("{R}/{service}/restart"),
                None,
                true,
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert!(body["operation_id"].is_string());
    }
    let (status, body) = e
        .call(Some(&a), "POST", &format!("{R}/web/restart"), None, true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::TOO_MANY_REQUESTS, "too_many_restarts")
    );
    // The limit is per account.
    assert_eq!(
        e.call(Some(&b), "POST", &format!("{R}/php/restart"), None, true)
            .await
            .0,
        StatusCode::ACCEPTED
    );
    let ops: Vec<(String, String)> = sqlx::query_as(
        "SELECT payload ->> 'service', payload ->> 'username' FROM operations
         WHERE kind = 'restart_service' AND tenant_id = $1 ORDER BY created_at",
    )
    .bind(tenant)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        ops,
        [("web", "alice"), ("php", "alice"), ("web", "alice")]
            .map(|(s, u)| (s.to_owned(), u.to_owned()))
    );
    // Only a running account.
    sqlx::query("UPDATE tenants SET status = 'suspended' WHERE id = $1")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = e
        .call(Some(&a), "POST", &format!("{R}/web/restart"), None, true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tenant_not_running")
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_replace_and_reset_the_pages_visitors_see(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let plain = e
        .sign_in(account(&pool, "plainadmin", &["admin"]).await)
        .await;
    const P: &str = "/api/v1/admin/error-pages";
    assert_eq!(
        e.call(Some(&plain), "GET", P, None, false).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        e.call(Some(&a), "GET", P, None, false).await.0,
        StatusCode::FORBIDDEN
    );

    let (status, list) = e.call(Some(&root), "GET", P, None, false).await;
    assert_eq!(status, StatusCode::OK);
    let kinds: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "suspended_domain",
            "suspended_account",
            "not_found",
            "bad_gateway"
        ]
    );
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["is_custom"] == false && i["html"].as_str().unwrap().contains("<h1>"))
    );

    let (status, saved) = e
        .call(
            Some(&root),
            "PUT",
            &format!("{P}/not_found"),
            Some(json!({"html": "<p>gone</p>"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let item = saved["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "not_found")
        .unwrap();
    assert_eq!(
        (item["is_custom"].clone(), item["html"].clone()),
        (json!(true), json!("<p>gone</p>"))
    );
    for (path, body, want) in [
        ("not_found", json!({"html": ""}), "page_empty"),
        (
            "not_found",
            json!({"html": "x".repeat(20_000)}),
            "page_too_large",
        ),
        ("not_found", json!({"html": "a\u{0}b"}), "page_characters"),
    ] {
        let (status, resp) = e
            .call(Some(&root), "PUT", &format!("{P}/{path}"), Some(body), true)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
        assert_eq!(resp["errors"][0]["code"], want);
    }
    assert_eq!(
        e.call(
            Some(&root),
            "PUT",
            &format!("{P}/mystery"),
            Some(json!({"html": "<p>x</p>"})),
            true
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(
            Some(&plain),
            "PUT",
            &format!("{P}/not_found"),
            Some(json!({"html": "<p>x</p>"})),
            true
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        e.call(Some(&root), "DELETE", &format!("{P}/not_found"), None, true)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(Some(&root), "DELETE", &format!("{P}/not_found"), None, true)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (_, list) = e.call(Some(&root), "GET", P, None, false).await;
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["is_custom"] == false)
    );
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_logs WHERE action LIKE 'admin.error_page%' ORDER BY at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        ["admin.error_page_changed", "admin.error_page_reset"]
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_preview_link_shows_the_site_until_it_expires(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (_, alias) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(json!({"fqdn": "example.net", "kind": "alias", "parent_domain_id": main["id"]})),
            true,
        )
        .await;
    let path = format!("{CLIENT}/{}/previews", main["id"].as_str().unwrap());

    // No preview domain set: no previews.
    let (status, list) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(
        (status, list["enabled"].clone()),
        (StatusCode::OK, json!(false))
    );
    let (status, body) = e.call(Some(&a), "POST", &path, None, true).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "previews_off")
    );
    let mut tx = pool.begin().await.unwrap();
    builtpanel_settings::set(
        &e.settings,
        &mut tx,
        "domains",
        Scope::Global,
        json!({"preview_domain": "preview.panel-test.com", "preview_hours": 2})
            .as_object()
            .unwrap(),
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let before: i64 = sqlx::query_scalar("SELECT routes_version FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    let (status, link) = e.call(Some(&a), "POST", &path, None, true).await;
    assert_eq!(status, StatusCode::CREATED, "{link}");
    let host = link["host"].as_str().unwrap().to_owned();
    assert!(
        host.ends_with(".preview.panel-test.com")
            && host.len() == 16 + 1 + "preview.panel-test.com".len(),
        "{host}"
    );
    let left: i64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - now())::bigint FROM preview_links",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!((7000..=7200).contains(&left), "two hours: {left}");
    let after: i64 = sqlx::query_scalar("SELECT routes_version FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(after > before, "the web server is told");

    // While it lives the site answers for it (like an alias), and a certificate may be made.
    let routed = builtpanel_database::routes::domains(&pool, tenant)
        .await
        .unwrap();
    let preview = routed.iter().find(|d| d.fqdn == host).unwrap();
    assert_eq!(
        (preview.kind.as_str(), preview.parent_id),
        ("alias", Some(main["id"].as_str().unwrap().parse().unwrap()))
    );
    let files = builtpanel_web_config::site_files(&pool, tenant, "alice", "active")
        .await
        .unwrap();
    assert!(
        files[0]
            .1
            .contains(&format!("server_name example.com example.net {host};"))
            || files[0].1.contains(&host),
        "{}",
        files[0].1
    );
    assert!(
        builtpanel_database::domains::certificate_allowed(&pool, &host)
            .await
            .unwrap()
    );
    let (_, list) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(
        (
            list["items"].as_array().unwrap().len(),
            list["enabled"].clone()
        ),
        (1, json!(true))
    );

    // Not for an alias, not another account's; at most five at a time.
    let (status, body) = e
        .call(
            Some(&a),
            "POST",
            &format!("{CLIENT}/{}/previews", alias["id"].as_str().unwrap()),
            None,
            true,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "no_preview_for_alias")
    );
    assert_eq!(
        e.call(Some(&b), "POST", &path, None, true).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(Some(&b), "GET", &path, None, false).await.0,
        StatusCode::NOT_FOUND
    );
    for _ in 0..4 {
        assert_eq!(
            e.call(Some(&a), "POST", &path, None, true).await.0,
            StatusCode::CREATED
        );
    }
    let (status, body) = e.call(Some(&a), "POST", &path, None, true).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "limit_reached")
    );

    // Removed by hand.
    let id = link["id"].as_str().unwrap();
    assert_eq!(
        e.call(Some(&b), "DELETE", &format!("{path}/{id}"), None, true)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call(Some(&a), "DELETE", &format!("{path}/{id}"), None, true)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call(Some(&a), "DELETE", &format!("{path}/{id}"), None, true)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(
        !builtpanel_database::domains::certificate_allowed(&pool, &host)
            .await
            .unwrap()
    );

    // Expired: gone from the list, the routes and the certificate check at once,
    // and the sweep removes the rows and tells the web server.
    sqlx::query("UPDATE preview_links SET expires_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, list) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(list["items"], json!([]));
    let routed = builtpanel_database::routes::domains(&pool, tenant)
        .await
        .unwrap();
    assert!(
        routed
            .iter()
            .all(|d| !d.fqdn.ends_with(".preview.panel-test.com"))
    );
    let (_, files) = (
        0,
        builtpanel_web_config::site_files(&pool, tenant, "alice", "active")
            .await
            .unwrap(),
    );
    assert!(!files[0].1.contains("preview.panel-test.com"));
    let other: String = sqlx::query_scalar("SELECT host FROM preview_links LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        !builtpanel_database::domains::certificate_allowed(&pool, &other)
            .await
            .unwrap()
    );
    let version: i64 = sqlx::query_scalar("SELECT routes_version FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        builtpanel_database::previews::remove_expired(&pool)
            .await
            .unwrap(),
        4
    );
    let swept: i64 = sqlx::query_scalar("SELECT routes_version FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(swept > version);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_domains_page_cache_is_switched_purged_and_changes_the_web_file(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let (a, b) = (e.sign_in(alice).await, e.sign_in(bobby).await);
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let id = main["id"].as_str().unwrap().to_owned();
    let path = format!("{CLIENT}/{id}/page-cache");
    let purge = format!("{path}/purge");
    let version = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT routes_version FROM tenants WHERE id = $1")
                .bind(tenant)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    // Which web server file the tenant would get now.
    let file = || {
        let pool = pool.clone();
        async move {
            builtpanel_web_config::site_files(&pool, tenant, "alice", "active")
                .await
                .unwrap()
                .into_iter()
                .find(|(d, _)| d == "example.com")
                .map(|(_, text)| text)
                .unwrap_or_default()
        }
    };

    // Off until someone switches it on; reading is always open.
    let (status, off) = e.call(Some(&a), "GET", &path, None, false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        off,
        json!({"enabled": false, "ttl_minutes": 10, "purges": 0, "purged_at": null})
    );
    assert!(!file().await.contains("fastcgi_cache "));
    // A purge of a cache that never existed has nothing to purge.
    let (status, body) = e.call(Some(&a), "POST", &purge, None, true).await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("cache_never_on"))
    );

    // Changing needs the feature in the plan.
    sqlx::query(
        "UPDATE feature_sets SET all_features = false, features = ARRAY['domains']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = e
        .call(Some(&a), "PUT", &path, Some(json!({"enabled": true})), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
    sqlx::query(
        "UPDATE feature_sets SET features = ARRAY['domains', 'web_policy']::feature_key[]
         WHERE id = (SELECT feature_set_id FROM plans WHERE is_default)",
    )
    .execute(&pool)
    .await
    .unwrap();

    // On: the file has the cache, for the time that was asked.
    let before = version().await;
    let (status, on) = e
        .call(
            Some(&a),
            "PUT",
            &path,
            Some(json!({"enabled": true, "ttl_minutes": 30})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{on}");
    assert_eq!(on["enabled"], json!(true));
    assert_eq!(on["ttl_minutes"], json!(30));
    assert!(version().await > before, "the web server gets it");
    let text = file().await;
    assert!(text.contains("fastcgi_cache_valid 200 301 30m;"), "{text}");
    assert!(text.contains("fastcgi_cache_key \"1:"), "{text}");

    // A purge: the key changes, the web server gets the file, and it shows.
    let before = version().await;
    let (status, purged) = e.call(Some(&a), "POST", &purge, None, true).await;
    assert_eq!(status, StatusCode::OK, "{purged}");
    assert_eq!(purged["purges"], json!(1));
    assert!(purged["purged_at"].is_i64());
    assert!(version().await > before);
    assert!(file().await.contains("fastcgi_cache_key \"2:"));
    // Switching off removes the cache from the file and keeps the count.
    let (_, off_again) = e
        .call(
            Some(&a),
            "PUT",
            &path,
            Some(json!({"enabled": false})),
            true,
        )
        .await;
    assert_eq!(off_again["enabled"], json!(false));
    assert!(!file().await.contains("fastcgi_cache "));

    // A time out of range is refused with the field named; nothing changed.
    for ttl in [0, 1441] {
        let (status, body) = e
            .call(
                Some(&a),
                "PUT",
                &path,
                Some(json!({"enabled": true, "ttl_minutes": ttl})),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["errors"][0]["field"], json!("ttl_minutes"));
    }
    assert_eq!(
        e.call(
            Some(&a),
            "PUT",
            &path,
            Some(json!({"enabled": true, "x": 1})),
            true
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Not another account's.
    for (method, p) in [("GET", &path), ("POST", &purge)] {
        assert_eq!(
            e.call(Some(&b), method, p, None, method == "POST").await.0,
            StatusCode::NOT_FOUND,
            "{method}"
        );
    }
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_logs WHERE action LIKE 'domain.page_cache_%' ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "domain.page_cache_changed",
            "domain.page_cache_purged",
            "domain.page_cache_changed"
        ]
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_read_a_nodes_ssl_log_by_domain_or_node(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    e.call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let node: Uuid = sqlx::query_scalar("SELECT node_id FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    // Plays the node: answers each read with what it was asked; "slow" never.
    let answering = pool.clone();
    let player = tokio::spawn(async move {
        loop {
            let rows: Vec<(Uuid, Value)> = sqlx::query_as(
                "SELECT id, payload FROM operations WHERE kind = 'read_tls_log' AND status = 'pending'",
            )
            .fetch_all(&answering)
            .await
            .unwrap();
            for (id, payload) in rows {
                if payload["limit"] == 7 {
                    continue;
                }
                sqlx::query(
                    "UPDATE operations SET status = 'dispatched', attempts = 1 WHERE id = $1",
                )
                .bind(id)
                .execute(&answering)
                .await
                .unwrap();
                let out = json!({"type": "tls_log", "available": true, "partial": false, "entries": [
                    {"at_ms": 2000, "level": "error", "logger": "tls.obtain",
                     "host": payload["host"].as_str().unwrap_or("any.example"),
                     "message": format!("since {} limit {}", payload["since_ms"], payload["limit"]),
                     "error": "HTTP 429 rate limited"},
                    {"at_ms": 1000, "level": "info", "logger": "tls", "message": "cleaning storage unit"}]});
                sqlx::query("UPDATE operations SET status = 'succeeded', output = $2, finished_at = now() WHERE id = $1")
                    .bind(id)
                    .bind(out)
                    .execute(&answering)
                    .await
                    .unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    });
    let url = "/api/v1/admin/ssl/logs";

    // By domain: the domain's node is asked about that name.
    let (status, log) = e
        .call(
            Some(&root),
            "GET",
            &format!("{url}?domain=Example.COM&since_ms=5&limit=20"),
            None,
            false,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{log}");
    assert_eq!(log["node_id"], node.to_string());
    assert_eq!(log["available"], true);
    assert_eq!(log["entries"][0]["domain"], "example.com");
    assert_eq!(log["entries"][0]["message"], "since 5 limit 20");
    assert_eq!(log["entries"][0]["error"], "HTTP 429 rate limited");
    assert_eq!(log["entries"][1]["domain"], Value::Null);
    // By node: everything it logged.
    let (status, log) = e
        .call(
            Some(&root),
            "GET",
            &format!("{url}?node_id={node}"),
            None,
            false,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{log}");
    assert_eq!(log["entries"][0]["domain"], "any.example");
    assert_eq!(log["entries"][0]["message"], "since 0 limit 100");
    let sent: Value = sqlx::query_scalar(
        "SELECT payload FROM operations WHERE kind = 'read_tls_log' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(sent.get("host").is_none(), "{sent}");
    // A node that does not answer in time: the read is named, to ask again.
    let (status, body) = e
        .call(
            Some(&root),
            "GET",
            &format!("{url}?node_id={node}&limit=7"),
            None,
            false,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body["operation_id"].as_str().is_some(), "{body}");

    // Wrong questions.
    for (query, want) in [
        ("", StatusCode::UNPROCESSABLE_ENTITY),
        ("?domain=%20", StatusCode::UNPROCESSABLE_ENTITY),
        ("?domain=not_a_name!", StatusCode::UNPROCESSABLE_ENTITY),
        (
            "?domain=example.com&limit=0",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "?domain=example.com&limit=501",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "?domain=example.com&since_ms=-1",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("?domain=nowhere.com", StatusCode::NOT_FOUND),
    ] {
        let (status, body) = e
            .call(Some(&root), "GET", &format!("{url}{query}"), None, false)
            .await;
        assert_eq!(status, want, "{query}: {body}");
    }
    let (status, body) = e
        .call(
            Some(&root),
            "GET",
            &format!("{url}?node_id={}", Uuid::now_v7()),
            None,
            false,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Clients cannot read it.
    assert_eq!(
        e.call(
            Some(&a),
            "GET",
            &format!("{url}?node_id={node}"),
            None,
            false
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    player.abort();
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_choose_and_reset_the_certificates_of_a_nodes_services(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, tenant) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let node: Uuid = sqlx::query_scalar("SELECT node_id FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
    let url = "/api/v1/admin/ssl/services";
    let list = || async {
        let (status, body) = e
            .call(
                Some(&root),
                "GET",
                &format!("{url}?node_id={node}"),
                None,
                false,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let choose = |service: &str, body: Value| {
        let (e, root, path) = (&e, &root, format!("{url}/{service}"));
        async move { e.call(Some(root), "PUT", &path, Some(body), true).await }
    };

    // Nothing chosen: three services on their defaults.
    let shown = list().await;
    assert_eq!(shown["mail_hostname"], Value::Null);
    let services: Vec<&str> = shown["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["service"].as_str().unwrap())
        .collect();
    assert_eq!(services, ["panel", "mail", "ftp"]);
    assert!(
        shown["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["state"] == "default")
    );

    // Automatic for the mail server needs a name while the mail server has none.
    let (status, body) = choose("mail", json!({"node_id": node, "source": "automatic"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    sqlx::query("INSERT INTO mail_servers (node_id, hostname) VALUES ($1, 'mail.example.com')")
        .bind(node)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = choose("mail", json!({"node_id": node, "source": "automatic"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        (body["host"].clone(), body["version"].clone()),
        (json!("mail.example.com"), json!(1))
    );
    // The panel: an uploaded certificate, checked and kept sealed.
    let (chain, key) = make_certificate(&["panel.example.com"], -1, 90);
    let (status, body) = choose(
        "panel",
        json!({"node_id": node, "source": "custom", "certificate": chain, "private_key": key}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["host"], "panel.example.com");
    let sealed: Vec<u8> = sqlx::query_scalar(
        "SELECT private_key_enc FROM service_certificates WHERE node_id = $1 AND service = 'panel'",
    )
    .bind(node)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains("PRIVATE"));
    // The file server: the certificate a hosting account uploaded for its domain.
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let domain_id = main["id"].as_str().unwrap().to_owned();
    let (status, body) = choose(
        "ftp",
        json!({"node_id": node, "source": "domain", "domain_id": domain_id}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "no uploaded certificate yet: {body}"
    );
    let (shared, shared_key) = make_certificate(&["example.com", "ftp.example.com"], -1, 90);
    let (status, body) = e
        .call(
            Some(&a),
            "PUT",
            &format!("{CLIENT}/{domain_id}/ssl/custom"),
            Some(json!({"certificate": shared, "private_key": shared_key})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = choose(
        "ftp",
        json!({"node_id": node, "source": "domain", "domain_id": domain_id, "host": "ftp.example.com"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        (body["source"].clone(), body["host"].clone()),
        (json!("custom"), json!("ftp.example.com"))
    );

    // Refused: a name the certificate does not cover, a self-signed panel, an expired one, an
    // unknown source, service or node, and a client.
    let (other, other_key) = make_certificate(&["other.example.com"], -1, 90);
    let (old, old_key) = make_certificate(&["panel.example.com"], -30, -1);
    for (service, body, want) in [
        (
            "panel",
            json!({"node_id": node, "source": "custom", "host": "panel.example.com", "certificate": other, "private_key": other_key}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "panel",
            json!({"node_id": node, "source": "custom", "certificate": old, "private_key": old_key}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "panel",
            json!({"node_id": node, "source": "custom", "certificate": "x"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "panel",
            json!({"node_id": node, "source": "self_signed"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "mail",
            json!({"node_id": node, "source": "automatic", "host": "not a name"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "mail",
            json!({"node_id": node, "source": "other"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "dns",
            json!({"node_id": node, "source": "automatic"}),
            StatusCode::NOT_FOUND,
        ),
        (
            "mail",
            json!({"node_id": Uuid::now_v7(), "source": "automatic"}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, got) = choose(service, body.clone()).await;
        assert_eq!(status, want, "{service} {body}: {got}");
    }
    assert_eq!(
        e.call(
            Some(&a),
            "PUT",
            &format!("{url}/mail"),
            Some(json!({"node_id": node, "source": "automatic"})),
            true
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        e.call(
            Some(&a),
            "GET",
            &format!("{url}?node_id={node}"),
            None,
            false
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // All three wait for the node; once it has them and reports, the list says so.
    let shown = list().await;
    assert_eq!(shown["mail_hostname"], "mail.example.com");
    assert!(
        shown["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["state"] == "pending"),
        "{shown}"
    );
    builtpanel_database::service_certificates::applied(&pool, node, "mail", 1, None)
        .await
        .unwrap();
    builtpanel_database::service_certificates::applied(
        &pool,
        node,
        "ftp",
        1,
        Some("the file server failed"),
    )
    .await
    .unwrap();
    let names = vec!["mail.example.com".to_owned()];
    let mut conn = pool.acquire().await.unwrap();
    builtpanel_database::service_certificates::record_reported(
        &mut conn,
        node,
        &[builtpanel_database::service_certificates::Reported {
            service: "mail",
            source: "automatic",
            host: Some("mail.example.com"),
            certificate: Some(
                builtpanel_database::service_certificates::ReportedCertificate {
                    issuer: "R11",
                    not_before: 1_000,
                    not_after: 2_000_000_000,
                    key_type: Some("p256"),
                    names: &names,
                },
            ),
            error: None,
        }],
    )
    .await
    .unwrap();
    drop(conn);
    let shown = list().await;
    let item = |s: &str| {
        shown["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["service"] == s)
            .unwrap()
            .clone()
    };
    assert_eq!(item("mail")["state"], "applied");
    assert_eq!(item("mail")["certificate"]["issuer"], "R11");
    assert_eq!(
        item("mail")["certificate"]["names"],
        json!(["mail.example.com"])
    );
    assert_eq!(
        (item("ftp")["state"].clone(), item("ftp")["error"].clone()),
        (json!("failed"), json!("the file server failed"))
    );
    assert_eq!(item("panel")["state"], "pending");
    assert!(!shown.to_string().contains("PRIVATE"));

    // Reset: the panel back to the web server's own, the mail server to a self-signed one for
    // the name it had.
    let (status, body) = e
        .call(
            Some(&root),
            "DELETE",
            &format!("{url}/panel?node_id={node}"),
            None,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["source"], "automatic");
    let (status, body) = e
        .call(
            Some(&root),
            "DELETE",
            &format!("{url}/mail?node_id={node}"),
            None,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        (
            body["source"].clone(),
            body["host"].clone(),
            body["version"].clone()
        ),
        (json!("self_signed"), json!("mail.example.com"), json!(2))
    );
    let chain: Option<String> = sqlx::query_scalar(
        "SELECT chain_pem FROM service_certificates WHERE node_id = $1 AND service = 'panel'",
    )
    .bind(node)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(chain, None, "the uploaded one is forgotten");
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_logs WHERE action LIKE 'ssl.service%' ORDER BY at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "ssl.service_certificate_set",
            "ssl.service_certificate_set",
            "ssl.service_certificate_set",
            "ssl.service_certificate_reset",
            "ssl.service_certificate_reset"
        ]
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_revoke_a_certificate_and_hear_what_the_ca_said(pool: PgPool) {
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let id_of = |v: &Value| v["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let mut ids = Vec::new();
    for name in ["example.com", "second.org", "custom.net", "slow.dev"] {
        ids.push(id_of(
            &e.call(Some(&a), "POST", CLIENT, Some(domain(name)), true)
                .await
                .1,
        ));
    }
    let [main, refused, custom, slow] = ids[..] else {
        unreachable!()
    };
    sqlx::query(
        "INSERT INTO certificates (domain_id, kind, issuer, not_before, not_after, chain_pem, private_key_enc)
         VALUES ($1, 'custom', 'My CA', now() - interval '1 day', now() + interval '300 days', 'x', '\\x00'::bytea)",
    )
    .bind(custom)
    .execute(&pool)
    .await
    .unwrap();
    // Plays the node: revokes example.com, refuses second.org, never answers slow.dev.
    let answering = pool.clone();
    let player = tokio::spawn(async move {
        loop {
            let rows: Vec<(Uuid, Value)> = sqlx::query_as(
                "SELECT id, payload FROM operations WHERE kind = 'revoke_certificate' AND status = 'pending'",
            )
            .fetch_all(&answering)
            .await
            .unwrap();
            for (id, payload) in rows {
                let host = payload["host"].as_str().unwrap().to_owned();
                if host == "slow.dev" {
                    continue;
                }
                let (status, output, error) = if host == "example.com" {
                    (
                        "succeeded",
                        Some(json!({"type": "certificate_revoked", "host": host,
                            "issuer": "acme-v02.api.letsencrypt.org-directory", "renewing": true})),
                        None,
                    )
                } else {
                    (
                        "failed",
                        None,
                        Some(json!({"code": "invalid_arguments",
                            "message": "no account of the web server holds this certificate"})),
                    )
                };
                // As the dispatcher does: sent first, then its answer.
                sqlx::query(
                    "UPDATE operations SET status = 'dispatched', attempts = 1 WHERE id = $1",
                )
                .bind(id)
                .execute(&answering)
                .await
                .unwrap();
                sqlx::query(
                    "UPDATE operations SET status = $2, output = $3, error = $4, finished_at = now() WHERE id = $1",
                )
                .bind(id)
                .bind(status)
                .bind(output)
                .bind(error)
                .execute(&answering)
                .await
                .unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    });
    let url = "/api/v1/admin/ssl/revoke";
    let revoke = |id: Uuid, reason: &str| json!({"domain_id": id, "reason": reason});

    let (status, done) = e
        .call(
            Some(&root),
            "POST",
            url,
            Some(revoke(main, "key_compromise")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(
        done,
        json!({"domain": "example.com", "issuer": "acme-v02.api.letsencrypt.org-directory", "renewing": true})
    );
    let sent: Value = sqlx::query_scalar(
        "SELECT payload FROM operations WHERE kind = 'revoke_certificate' ORDER BY created_at LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sent["host"], "example.com");
    assert_eq!(sent["reason"], "key_compromise");
    // The CA (or the node) refuses: said back.
    let (status, body) = e
        .call(
            Some(&root),
            "POST",
            url,
            Some(revoke(refused, "superseded")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("refused_by_node"), "{body}");
    assert!(
        body.to_string().contains("no account of the web server"),
        "{body}"
    );
    // Uploaded certificates are not revoked here; unknown domains are not found.
    let (status, body) = e
        .call(
            Some(&root),
            "POST",
            url,
            Some(revoke(custom, "unspecified")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("custom_certificate"), "{body}");
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            url,
            Some(revoke(Uuid::now_v7(), "unspecified")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A reason the CA does not take, and clients, are refused.
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            url,
            Some(revoke(main, "ca_compromise")),
            true,
        )
        .await;
    assert!(status.is_client_error(), "{status}");
    assert_eq!(
        e.call(
            Some(&a),
            "POST",
            url,
            Some(revoke(main, "unspecified")),
            true
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // A node that does not answer in time: the operation is named.
    let (status, body) = e
        .call(
            Some(&root),
            "POST",
            url,
            Some(revoke(slow, "superseded")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body["operation_id"].as_str().is_some(), "{body}");
    player.abort();
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE action = 'ssl.revoke_requested'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited, 3);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_list_add_resync_and_delete_every_zone(pool: PgPool) {
    const ZONES: &str = "/api/v1/admin/dns/zones";
    let e = env(&pool).await;
    let (alice, alice_tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let a = e.sign_in(alice).await;
    let b = e.sign_in(bobby).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    sqlx::query("UPDATE nodes SET public_ip = '192.0.2.10'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;
    let (_, sub) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(
                json!({"fqdn": "blog.example.com", "kind": "sub", "parent_domain_id": main["id"]}),
            ),
            true,
        )
        .await;
    e.call(Some(&a), "POST", CLIENT, Some(domain("second.org")), true)
        .await;
    e.call(Some(&b), "POST", CLIENT, Some(domain("bobby.net")), true)
        .await;
    sqlx::query(
        "UPDATE dns_zones SET status = 'error', last_error = 'refused' WHERE name = 'second.org'",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Every zone, by name, with its account, records and state; subdomains have none.
    let (status, all) = e.call(Some(&root), "GET", ZONES, None, false).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["total"], 3);
    let names = |v: &Value| -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(&all), ["bobby.net", "example.com", "second.org"]);
    let example = &all["items"][1];
    assert_eq!(example["username"], "alice");
    assert_eq!(example["domain_id"], main["id"]);
    assert_eq!(
        example["records"], 5,
        "the template's four lines and blog's A record"
    );
    assert_eq!(example["min_ttl"], 3600);
    assert_eq!(example["status"], "pending");

    // Filters: text in the zone or the username, the state, one account.
    let (_, found) = e
        .call(Some(&root), "GET", &format!("{ZONES}?q=bobby"), None, false)
        .await;
    assert_eq!(names(&found), ["bobby.net"]);
    let (_, failed) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ZONES}?status=error"),
            None,
            false,
        )
        .await;
    assert_eq!(names(&failed), ["second.org"]);
    assert_eq!(failed["items"][0]["last_error"], "refused");
    let (_, mine) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ZONES}?tenant_id={alice_tenant}&limit=1"),
            None,
            false,
        )
        .await;
    assert_eq!(
        (mine["total"].as_i64(), names(&mine)),
        (Some(2), vec!["example.com".to_owned()])
    );
    let (status, bad) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ZONES}?status=gone&limit=0"),
            None,
            false,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");

    // Clients do not get in.
    let (status, _) = e.call(Some(&a), "GET", ZONES, None, false).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Resync makes zones pending at once, also one the server refused.
    let zone_id = |name: &str| {
        let pool = pool.clone();
        let name = name.to_owned();
        async move {
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM dns_zones WHERE name = $1")
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let second = zone_id("second.org").await;
    let (status, done) = e
        .call(
            Some(&root),
            "POST",
            &format!("{ZONES}/resync"),
            Some(json!({"zone_ids": [second, Uuid::nil()]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["zones"], json!(["second.org"]));
    let state: (String, Option<String>) =
        sqlx::query_as("SELECT status, last_error FROM dns_zones WHERE id = $1")
            .bind(second)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, ("pending".to_owned(), None));
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            &format!("{ZONES}/resync"),
            Some(json!({"zone_ids": []})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Deleting a zone keeps the domain and queues the name for the DNS server.
    let example_zone = zone_id("example.com").await;
    let (status, done) = e
        .call(
            Some(&root),
            "DELETE",
            ZONES,
            Some(json!({"zone_ids": [example_zone]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["zones"], json!(["example.com"]));
    let left: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM domains WHERE fqdn = 'example.com'),
                (SELECT count(*) FROM dns_zone_removals WHERE name = 'example.com')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, (1, 1));

    // Adding it back: from the default template, with the domain's address.
    let (status, made) = e
        .call(
            Some(&root),
            "POST",
            ZONES,
            Some(json!({"domain_id": main["id"]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["name"], "example.com");
    assert_eq!(made["records"], 4);
    assert!(
        zone_lines(&pool, "example.com")
            .await
            .contains(&"@ A 192.0.2.10".to_owned())
    );
    let queued: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dns_zone_removals WHERE name = 'example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(queued, 0, "the server keeps the zone it has");

    // Again: it has one now. A subdomain never gets one. Unknown domain or template: 404.
    let (status, again) = e
        .call(
            Some(&root),
            "POST",
            ZONES,
            Some(json!({"domain_id": main["id"]})),
            true,
        )
        .await;
    assert_eq!(
        (status, code(&again)),
        (StatusCode::CONFLICT, "zone_exists")
    );
    let (status, nested) = e
        .call(
            Some(&root),
            "POST",
            ZONES,
            Some(json!({"domain_id": sub["id"]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{nested}");
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            ZONES,
            Some(json!({"domain_id": Uuid::nil()})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    e.call(
        Some(&root),
        "DELETE",
        ZONES,
        Some(json!({"zone_ids": [zone_id("example.com").await]})),
        true,
    )
    .await;
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            ZONES,
            Some(json!({"domain_id": main["id"], "template_id": Uuid::nil()})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_logs WHERE action LIKE 'dns.zone%' ORDER BY at, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "dns.zones_resync",
            "dns.zones_deleted",
            "dns.zone_created",
            "dns.zones_deleted"
        ]
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn the_blacklist_closes_names_exactly_or_below_and_the_panels_own_names(pool: PgPool) {
    const LIST: &str = "/api/v1/admin/dns/blacklist";
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (status, _) = e
        .call(
            Some(&a),
            "POST",
            CLIENT,
            Some(domain("shop.example.org")),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    // Many at once; `*.` means the name and below; a name already hosted is told, not touched.
    let (status, added) = e
        .call(
            Some(&root),
            "POST",
            LIST,
            Some(json!({"names": "Bank.com, *.example.org\nexact.net", "reason": "phishing"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    assert_eq!(added["added"].as_array().unwrap().len(), 3);
    assert_eq!(added["existing"], 0);
    assert_eq!(
        added["hosted"],
        json!([{"name": "example.org", "domains": ["shop.example.org"]}])
    );
    let (_, again) = e
        .call(
            Some(&root),
            "POST",
            LIST,
            Some(json!({"names": "bank.com"})),
            true,
        )
        .await;
    assert_eq!(
        (
            again["added"].as_array().unwrap().len(),
            again["existing"].as_u64()
        ),
        (0, Some(1))
    );
    let (status, bad) = e
        .call(
            Some(&root),
            "POST",
            LIST,
            Some(json!({"names": "no way!"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            LIST,
            Some(json!({"names": "a.net", "match": "glob"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, list) = e.call(Some(&root), "GET", LIST, None, false).await;
    assert_eq!(status, StatusCode::OK);
    let rules: Vec<(String, String)> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_owned(),
                r["match"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        rules,
        [
            ("bank.com".to_owned(), "exact".to_owned()),
            ("exact.net".to_owned(), "exact".to_owned()),
            ("example.org".to_owned(), "suffix".to_owned()),
        ]
    );
    assert_eq!(list["items"][0]["reason"], "phishing");

    // What is closed, and what is not.
    sqlx::query("UPDATE nodes SET hostname = 'server1.host.net'")
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    builtpanel_settings::set(
        &e.settings,
        &mut tx,
        "domains",
        Scope::Global,
        json!({"nameserver_1": "ns1.host.net."})
            .as_object()
            .unwrap(),
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    for name in [
        "bank.com",
        "example.org",
        "new.example.org",
        "exact.net",
        "server1.host.net",
        "ns1.host.net",
    ] {
        let (status, body) = e
            .call(Some(&a), "POST", CLIENT, Some(domain(name)), true)
            .await;
        assert_eq!(
            (status, body["errors"][0]["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("domain_blocked")),
            "{name}"
        );
        assert!(
            !body.to_string().contains("phishing"),
            "the reason is for administrators"
        );
    }
    for name in [
        "www.bank.com",
        "example.org.uk",
        "sub.exact.net",
        "host.net",
    ] {
        let (status, body) = e
            .call(Some(&a), "POST", CLIENT, Some(domain(name)), true)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
    // Administrators adding for an account are held to the same list.
    let (status, body) = e
        .call(
            Some(&root),
            "POST",
            ADMIN,
            Some(json!({"fqdn": "other.example.org", "user_id": alice})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Deleting opens the name again.
    let id = list["items"][0]["id"].clone();
    let (status, removed) = e
        .call(
            Some(&root),
            "DELETE",
            LIST,
            Some(json!({"ids": [id]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(removed["names"], json!(["bank.com"]));
    let (status, _) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("bank.com")), true)
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = e.call(Some(&a), "GET", LIST, None, false).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn administrators_set_the_ttl_of_many_zones_after_a_preview(pool: PgPool) {
    const TTL: &str = "/api/v1/admin/dns/ttl";
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    sqlx::query("UPDATE nodes SET public_ip = '192.0.2.10'")
        .execute(&pool)
        .await
        .unwrap();
    for name in ["one.com", "two.com", "three.com"] {
        e.call(Some(&a), "POST", CLIENT, Some(domain(name)), true)
            .await;
    }
    // Each zone: A, MX, TXT, CNAME at 3600. One record of one.com is at 300 already.
    sqlx::query("UPDATE dns_zones SET status = 'active'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE dns_records SET ttl = 300 WHERE rtype = 'TXT'
         AND zone_id = (SELECT id FROM dns_zones WHERE name = 'one.com')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let ttls = |zone: &str| {
        let pool = pool.clone();
        let zone = zone.to_owned();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT r.rtype || '=' || r.ttl FROM dns_records r JOIN dns_zones z ON z.id = r.zone_id
                 WHERE z.name = $1 ORDER BY r.rtype",
            )
            .bind(zone)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };

    // Preview of every zone's address records: nothing changes.
    let only_a = json!({"ttl": 600, "types": ["a", "AAAA"]});
    let (status, preview) = e
        .call(
            Some(&root),
            "POST",
            &format!("{TTL}/preview"),
            Some(only_a.clone()),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(
        (preview["zones"].as_i64(), preview["records"].as_i64()),
        (Some(3), Some(3))
    );
    assert_eq!(
        ttls("two.com").await,
        ["A=3600", "CNAME=3600", "MX=3600", "TXT=3600"]
    );

    // Applying matches the preview, and makes the zones pending for the sync.
    let (status, done) = e.call(Some(&root), "POST", TTL, Some(only_a), true).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(
        (done["zones"].as_u64(), done["records"].as_i64()),
        (Some(3), Some(3))
    );
    assert_eq!(done["template_updated"], false);
    assert_eq!(
        ttls("two.com").await,
        ["A=600", "CNAME=3600", "MX=3600", "TXT=3600"]
    );
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dns_zones WHERE status = 'pending'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, 3);

    // Only records at a given TTL, in one zone; the template too.
    let one: Uuid = sqlx::query_scalar("SELECT id FROM dns_zones WHERE name = 'one.com'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (_, done) = e
        .call(
            Some(&root),
            "POST",
            TTL,
            Some(json!({"ttl": 900, "zone_ids": [one], "only_ttl": 3600, "update_template": true})),
            true,
        )
        .await;
    assert_eq!(
        (done["zones"].as_u64(), done["records"].as_i64()),
        (Some(1), Some(2))
    );
    assert_eq!(done["template_updated"], true);
    assert_eq!(
        ttls("one.com").await,
        ["A=600", "CNAME=900", "MX=900", "TXT=300"]
    );
    assert_eq!(
        ttls("three.com").await,
        ["A=600", "CNAME=3600", "MX=3600", "TXT=3600"]
    );
    let template_ttls: Vec<i64> = sqlx::query_scalar(
        "SELECT (line->>'ttl')::bigint FROM dns_zone_templates, jsonb_array_elements(records) line
         WHERE is_default",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(!template_ttls.is_empty() && template_ttls.iter().all(|t| *t == 900));
    let (_, made) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("four.com")), true)
        .await;
    assert_eq!(made["fqdn"], "four.com");
    assert_eq!(
        ttls("four.com").await,
        ["A=900", "CNAME=900", "MX=900", "TXT=900"]
    );

    // Out of range, unknown types, no zones: refused, nothing changes.
    for bad in [
        json!({"ttl": 59}),
        json!({"ttl": 86_401}),
        json!({"ttl": 600, "types": ["PTR"]}),
        json!({"ttl": 600, "types": []}),
        json!({"ttl": 600, "zone_ids": []}),
    ] {
        let (status, body) = e
            .call(Some(&root), "POST", TTL, Some(bad.clone()), true)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
    let (status, _) = e
        .call(
            Some(&a),
            "POST",
            &format!("{TTL}/preview"),
            Some(json!({"ttl": 600})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE action = 'dns.ttl_changed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audits, 2);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn cleanup_shows_where_the_dns_server_and_the_panel_disagree_and_fixes_what_is_chosen(
    pool: PgPool,
) {
    const CLEANUP: &str = "/api/v1/admin/dns/cleanup";
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let (bobby, bobby_tenant) = client(&pool, "bobby", 10_001).await;
    let a = e.sign_in(alice).await;
    let b = e.sign_in(bobby).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    for (who, name) in [(&a, "pushed.com"), (&a, "notpushed.com"), (&b, "gone.com")] {
        e.call(Some(who), "POST", CLIENT, Some(domain(name)), true)
            .await;
    }
    // The server: one of ours, a hand-made zone, a zone the panel is removing anyway.
    e.dns.with(|s| {
        for z in ["pushed.com", "gone.com", "handmade.org", "leaving.net"] {
            s.zones.insert(z.to_owned(), Vec::new());
        }
    });
    sqlx::query("INSERT INTO dns_zone_removals (name) VALUES ('leaving.net')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tenants SET status = 'failed' WHERE id = $1")
        .bind(bobby_tenant)
        .execute(&pool)
        .await
        .unwrap();

    let (status, report) = e.call(Some(&root), "GET", CLEANUP, None, false).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["server_only"], json!([{"name": "handmade.org"}]));
    let names = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|z| z["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(&report["orphaned"]), ["gone.com"]);
    assert_eq!(report["orphaned"][0]["account_status"], "failed");
    assert_eq!(names(&report["panel_only"]), ["notpushed.com"]);
    assert_eq!(
        (
            report["server_zones"].as_u64(),
            report["panel_zones"].as_u64()
        ),
        (Some(4), Some(3))
    );
    // Looking changed nothing.
    assert_eq!(e.dns.with(|s| s.zones.len()), 4);

    // Applying: the hand-made zone goes from the server; a name of ours is never removed
    // there; the orphan is deleted; the missing one is pushed again.
    let gone = report["orphaned"][0]["id"].clone();
    let missing = report["panel_only"][0]["id"].clone();
    let (status, done) = e
        .call(
            Some(&root),
            "POST",
            CLEANUP,
            Some(json!({
                "remove_from_server": ["handmade.org", "pushed.com", "never.there"],
                "delete_zone_ids": [gone, missing],
                "resync_zone_ids": [missing],
            })),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["removed_from_server"], json!(["handmade.org"]));
    assert_eq!(done["skipped"], json!(["pushed.com", "never.there"]));
    assert_eq!(
        done["deleted"],
        json!(["gone.com"]),
        "only zones of accounts that are gone"
    );
    assert_eq!(done["resynced"], json!(["notpushed.com"]));
    assert!(
        e.dns
            .with(|s| !s.zones.contains_key("handmade.org") && s.zones.contains_key("pushed.com"))
    );
    let left: Vec<String> = sqlx::query_scalar("SELECT name FROM dns_zones ORDER BY name")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, ["notpushed.com", "pushed.com"]);

    // Nothing chosen; a DNS server that does not answer; clients.
    let (status, _) = e
        .call(Some(&root), "POST", CLEANUP, Some(json!({})), true)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    e.dns
        .fail_next(builtpanel_dns::DnsError::Unavailable("down".into()));
    let (status, body) = e.call(Some(&root), "GET", CLEANUP, None, false).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::SERVICE_UNAVAILABLE, "dns_unavailable")
    );
    let (status, _) = e.call(Some(&a), "GET", CLEANUP, None, false).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE action = 'dns.cleanup'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audits, 1);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn dnssec_keys_are_made_on_the_dns_server_kept_sealed_and_checked_at_the_parent(
    pool: PgPool,
) {
    let e = env(&pool).await;
    let (alice, alice_tenant) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("signed.com")), true)
        .await;
    let (_, other) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("other.com")), true)
        .await;
    let id = main["id"].as_str().unwrap().to_owned();
    let admin_path = format!("/api/v1/admin/domains/{id}/dns/dnssec");
    let client_path = format!("/api/v1/client/domains/{id}/dns/dnssec");

    // Not on the DNS server yet: refused.
    let (status, body) = e
        .call(Some(&root), "POST", &admin_path, Some(json!({})), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "zone_not_on_server")
    );
    e.dns.with(|s| {
        s.zones.insert("signed.com".to_owned(), Vec::new());
        s.zones.insert("other.com".to_owned(), Vec::new());
    });
    sqlx::query("UPDATE dns_zones SET status = 'active'")
        .execute(&pool)
        .await
        .unwrap();

    let (status, off) = e.call(Some(&root), "GET", &admin_path, None, false).await;
    assert_eq!(status, StatusCode::OK, "{off}");
    assert_eq!(
        (off["enabled"].as_bool(), off["parent_ds"].as_str()),
        (Some(false), Some("absent"))
    );

    // The default: one active CSK with ECDSA P-256, and its DS for the registrar.
    let (status, on) = e
        .call(Some(&root), "POST", &admin_path, Some(json!({})), true)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{on}");
    assert_eq!(on["enabled"], true);
    let csk = &on["keys"][0];
    assert_eq!(
        (csk["key_type"].as_str(), csk["algorithm_number"].as_u64()),
        (Some("csk"), Some(13))
    );
    assert_eq!(csk["active"], true);
    let tag = csk["key_tag"].as_i64().unwrap();
    assert!(
        csk["ds"][0]
            .as_str()
            .unwrap()
            .starts_with(&format!("{tag} 13 2 "))
    );
    assert!(
        !on.to_string().contains("mock-private"),
        "the private key is never given out"
    );
    // Kept sealed: the stored bytes are not the private key, and open with the master key.
    let (sealed, dnskey): (Vec<u8>, String) =
        sqlx::query_as("SELECT private_key_enc, dnskey FROM dns_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains("mock-private"));
    let zone_id: Uuid = sqlx::query_scalar("SELECT id FROM dns_zones WHERE name = 'signed.com'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let opened = builtpanel_auth_core::secretbox::MasterKey::from_bytes(&[7u8; 32])
        .open(
            &builtpanel_database::dns_keys::key_context(zone_id, &dnskey),
            &sealed,
        )
        .unwrap();
    assert!(
        String::from_utf8(opened)
            .unwrap()
            .starts_with("mock-private-signed.com-")
    );

    // The parent: our DS, then someone else's.
    e.resolver
        .answer_ds("signed.com", vec![u16::try_from(tag).unwrap()]);
    let (_, view) = e.call(Some(&root), "GET", &admin_path, None, false).await;
    assert_eq!(view["parent_ds"], "present");
    e.resolver.answer_ds("signed.com", vec![1]);
    let (_, view) = e.call(Some(&root), "GET", &admin_path, None, false).await;
    assert_eq!(view["parent_ds"], "other");

    // A KSK and ZSK pair with RSA, made inactive, then turned on, then one removed.
    let (status, pair) = e
        .call(
            Some(&root),
            "POST",
            &admin_path,
            Some(json!({"key_type": "ksk_zsk", "algorithm": "RSASHA256", "active": false})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{pair}");
    let kinds: Vec<(&str, bool, usize)> = pair["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| {
            (
                k["key_type"].as_str().unwrap(),
                k["active"].as_bool().unwrap(),
                k["ds"].as_array().unwrap().len(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [("csk", true, 1), ("ksk", false, 1), ("zsk", false, 0)]
    );
    let zsk = pair["keys"][2]["id"].as_str().unwrap().to_owned();
    let (status, changed) = e
        .call(
            Some(&root),
            "PATCH",
            &format!("{admin_path}/keys/{zsk}"),
            Some(json!({"active": true})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["keys"][2]["active"], true);
    assert!(e.dns.with(|s| {
        s.keys["signed.com"]
            .iter()
            .all(|(k, _)| k.key_type != builtpanel_dns::dnssec::KeyType::Zsk || k.active)
    }));
    let (status, fewer) = e
        .call(
            Some(&root),
            "DELETE",
            &format!("{admin_path}/keys/{zsk}"),
            None,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{fewer}");
    assert_eq!(fewer["keys"].as_array().unwrap().len(), 2);
    assert_eq!(e.dns.with(|s| s.keys["signed.com"].len()), 2);
    let (status, bad) = e
        .call(
            Some(&root),
            "POST",
            &admin_path,
            Some(json!({"algorithm": "RSASHA1"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");

    // The zone list shows it signed.
    let (_, zones) = e
        .call(Some(&root), "GET", "/api/v1/admin/dns/zones", None, false)
        .await;
    let flags: Vec<(String, bool)> = zones["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|z| {
            (
                z["name"].as_str().unwrap().to_owned(),
                z["dnssec"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        flags,
        [
            ("other.com".to_owned(), false),
            ("signed.com".to_owned(), true)
        ]
    );

    // Many at once: signed zones are left out.
    let other_zone: Uuid = sqlx::query_scalar("SELECT id FROM dns_zones WHERE name = 'other.com'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (status, bulk) = e
        .call(
            Some(&root),
            "POST",
            "/api/v1/admin/dns/dnssec",
            Some(json!({"zone_ids": [other_zone, zone_id, Uuid::nil()], "algorithm": "14"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bulk}");
    assert_eq!(bulk["signed"], json!(["other.com"]));
    let reasons: Vec<&str> = bulk["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["signed_already", "not_found"]);
    assert_eq!(
        e.dns.with(|s| s.keys["other.com"][0].0.algorithm.number()),
        14
    );

    // The account: it reads; changing needs the plan's dnssec feature.
    let (status, mine) = e.call(Some(&a), "GET", &client_path, None, false).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(mine["allowed"], true);
    sqlx::query(
        "UPDATE tenants SET plan_id = (SELECT id FROM plans WHERE name = 'basic') WHERE id = $1",
    )
    .bind(alice_tenant)
    .execute(&pool)
    .await
    .unwrap();
    let (_, mine) = e.call(Some(&a), "GET", &client_path, None, false).await;
    assert_eq!(mine["allowed"], false);
    let (status, body) = e.call(Some(&a), "DELETE", &client_path, None, true).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "feature_disabled")
    );
    // Another account's domain is not there.
    let (bobby, _) = client(&pool, "bobby", 10_001).await;
    let b = e.sign_in(bobby).await;
    let (status, _) = e.call(Some(&b), "GET", &client_path, None, false).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Off: every key goes from the server and the panel; the DS left at the parent is said.
    let (status, gone) = e.call(Some(&root), "DELETE", &admin_path, None, true).await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(
        (
            gone["removed"].as_u64(),
            gone["parent_ds_remains"].as_bool()
        ),
        (Some(2), Some(true))
    );
    assert_eq!(e.dns.with(|s| s.keys["signed.com"].len()), 0);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM dns_keys WHERE zone_id = $1")
        .bind(zone_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    let _ = other;
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT action FROM audit_logs WHERE action LIKE 'dns.dnssec%' ORDER BY action",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "dns.dnssec_bulk_signed",
            "dns.dnssec_disabled",
            "dns.dnssec_key_changed",
            "dns.dnssec_key_created",
            "dns.dnssec_key_deleted"
        ]
    );
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn dns_cluster_servers_get_every_zone_and_are_turned_off_after_failures(pool: PgPool) {
    use builtpanel_dns::{DnsError, cluster::ClusterStats};
    const SERVERS: &str = "/api/v1/admin/dns/servers";
    let e = env(&pool).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    let mut domain_ids = Vec::new();
    for name in ["one.com", "two.com"] {
        let (status, body) = e
            .call(Some(&a), "POST", CLIENT, Some(domain(name)), true)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        domain_ids.push(body["id"].as_str().unwrap().to_owned());
    }

    // A wrong key, or an address that does not answer: refused with the reason.
    for (url, key, why) in [
        ("http://ns2.test:8081", "bad-key", "401"),
        ("http://down.test:8081", "good-key", "connection refused"),
    ] {
        let (status, body) = e
            .call(
                Some(&root),
                "POST",
                SERVERS,
                Some(json!({"name": "ns2", "api_url": url, "api_key": key})),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["errors"][0]["code"], "unreachable");
        assert!(body.to_string().contains(why), "{body}");
    }
    for bad in [
        json!({"name": "x", "api_url": "ftp://ns2.test", "api_key": "good-key"}),
        json!({"name": "x", "api_url": "http://ns2.test/api", "api_key": "good-key"}),
        json!({"name": "x", "api_url": "http://ns2.test", "api_key": "good-key", "role": "replica"}),
        json!({"name": "x", "api_url": "http://ns2.test", "api_key": "good-key", "failure_limit": 10_001}),
    ] {
        let (status, body) = e
            .call(Some(&root), "POST", SERVERS, Some(bad.clone()), true)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }

    // Added once it answers; the key is kept sealed and never shown.
    let (status, ns2) = e
        .call(
            Some(&root),
            "POST",
            SERVERS,
            Some(
                json!({"name": "ns2 Frankfurt", "hostname": "NS2.example.net.",
                        "api_url": "http://ns2.test:8081/", "api_key": "good-key"}),
            ),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ns2}");
    assert_eq!(ns2["api_url"], "http://ns2.test:8081");
    assert_eq!(ns2["hostname"], "ns2.example.net");
    assert_eq!(ns2["role"], "secondary");
    assert_eq!(ns2["status"], "online");
    assert_eq!(ns2["version"], "Mock DNS 1");
    assert_eq!(ns2["failure_limit"], 10);
    assert!(!ns2.to_string().contains("good-key"));
    let sealed: Vec<u8> = sqlx::query_scalar("SELECT api_key_enc FROM dns_servers")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!sealed.windows(8).any(|w| w == b"good-key"));
    let (status, ns3) = e
        .call(
            Some(&root),
            "POST",
            SERVERS,
            Some(
                json!({"name": "ns3", "api_url": "http://ns3.test:8081", "api_key": "good-key",
                        "role": "primary", "failure_limit": 2}),
            ),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ns3}");
    let ns3_id = ns3["id"].as_str().unwrap().to_owned();
    let (status, body) = e
        .call(
            Some(&root),
            "POST",
            SERVERS,
            Some(json!({"name": "NS3", "api_url": "http://ns4.test", "api_key": "good-key"})),
            true,
        )
        .await;
    assert_eq!(
        (status, body["errors"][0]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("taken"))
    );
    let (srv2, srv3) = (
        e.cluster.server("http://ns2.test:8081"),
        e.cluster.server("http://ns3.test:8081"),
    );

    // The cluster off: nothing goes to them.
    let sync = e.cluster_sync(&pool);
    assert_eq!(sync.run_once().await, ClusterStats::default());
    let (status, overview) = e
        .call(
            Some(&root),
            "PUT",
            "/api/v1/admin/dns/cluster",
            Some(json!({"enabled": true})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(
        (
            overview["enabled"].as_bool(),
            overview["total_servers"].as_u64(),
            overview["total_zones"].as_i64()
        ),
        (Some(true), Some(2), Some(2))
    );

    // On: every zone reaches every server, with the name servers; then nothing is left to do.
    assert_eq!(sync.run_once().await.pushed, 4);
    for srv in [&srv2, &srv3] {
        srv.with(|s| {
            assert_eq!(s.zones.keys().collect::<Vec<_>>(), ["one.com", "two.com"]);
            assert_eq!(s.nameservers["one.com"], ["ns1.example.net."]);
            assert!(!s.zones["one.com"].is_empty(), "the template's records");
        });
    }
    assert_eq!(sync.run_once().await, ClusterStats::default());
    let (_, list) = e.call(Some(&root), "GET", SERVERS, None, false).await;
    for item in list["items"].as_array().unwrap() {
        assert_eq!(
            (item["zones_synced"].as_i64(), item["zones_behind"].as_i64()),
            (Some(2), Some(0)),
            "{item}"
        );
    }

    // A change reaches every server; so do DNSSEC keys, as the same keys.
    let one_zone: Uuid = sqlx::query_scalar("SELECT id FROM dns_zones WHERE name = 'one.com'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO dns_records (zone_id, name, rtype, content) VALUES ($1, 'cluster', 'A', '192.0.2.50')")
        .bind(one_zone)
        .execute(&pool)
        .await
        .unwrap();
    e.dns.with(|s| {
        s.zones.insert("one.com".to_owned(), Vec::new());
    });
    sqlx::query("UPDATE dns_zones SET status = 'active'")
        .execute(&pool)
        .await
        .unwrap();
    let (status, signed) = e
        .call(
            Some(&root),
            "POST",
            &format!("/api/v1/admin/domains/{}/dns/dnssec", domain_ids[0]),
            Some(json!({})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{signed}");
    let dnskey = signed["keys"][0]["dnskey"].as_str().unwrap().to_owned();
    assert_eq!(sync.run_once().await.pushed, 2);
    for srv in [&srv2, &srv3] {
        srv.with(|s| {
            assert!(s.zones["one.com"].iter().any(|r| r.content == "192.0.2.50"));
            assert_eq!(s.keys["one.com"].len(), 1);
            assert_eq!(s.keys["one.com"][0].0.dnskey, dnskey, "the same key");
        });
    }

    // One server down: the other still gets changes; the down one is told about, and turned off
    // after its limit of failures in a row (2).
    srv3.with(|s| {
        for _ in 0..20 {
            s.failures
                .push(DnsError::Unavailable("connection refused".into()));
        }
    });
    let two_zone: Uuid = sqlx::query_scalar("SELECT id FROM dns_zones WHERE name = 'two.com'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO dns_records (zone_id, name, rtype, content) VALUES ($1, 'late', 'A', '192.0.2.60')")
        .bind(two_zone)
        .execute(&pool)
        .await
        .unwrap();
    let stats = sync.run_once().await;
    assert_eq!((stats.pushed, stats.failed), (1, 1));
    assert!(srv2.with(|s| s.zones["two.com"].iter().any(|r| r.content == "192.0.2.60")));
    sync.check_health().await;
    let (_, list) = e.call(Some(&root), "GET", SERVERS, None, false).await;
    let down = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "ns3")
        .unwrap()
        .clone();
    assert_eq!(down["status"], "disabled", "{down}");
    assert_eq!(down["disabled_reason"], "failures");
    assert_eq!(down["zones_behind"], 1);
    assert!(
        down["last_error"]
            .as_str()
            .unwrap()
            .contains("connection refused")
    );
    let told: Vec<Value> = sqlx::query_scalar(
        "SELECT payload FROM outbox WHERE event_type = 'dns_server_down' ORDER BY created_at, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(told.len(), 2, "down, then turned off: {told:?}");
    assert_eq!(
        (told[0]["disabled"].as_bool(), told[1]["disabled"].as_bool()),
        (Some(false), Some(true))
    );
    assert_eq!(told[1]["name"], "ns3");
    srv3.with(|s| s.failures.clear());
    assert_eq!(
        sync.run_once().await,
        ClusterStats::default(),
        "off: left alone"
    );

    // Turned on again: what it missed arrives.
    let (status, body) = e
        .call(
            Some(&root),
            "PATCH",
            &format!("{SERVERS}/{ns3_id}"),
            Some(json!({"enabled": true, "failure_limit": 0})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (
            body["enabled"].as_bool(),
            body["failures"].as_i64(),
            body["failure_limit"].as_u64()
        ),
        (Some(true), Some(0), Some(0))
    );
    assert_eq!(sync.run_once().await.pushed, 1);
    assert!(srv3.with(|s| s.zones["two.com"].iter().any(|r| r.content == "192.0.2.60")));

    // A wrong new key is not taken.
    let (status, body) = e
        .call(
            Some(&root),
            "PATCH",
            &format!("{SERVERS}/{ns3_id}"),
            Some(json!({"api_key": "other-key"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A zone deleted in the panel leaves every server.
    let (status, body) = e
        .call(
            Some(&root),
            "DELETE",
            "/api/v1/admin/dns/zones",
            Some(json!({"zone_ids": [two_zone]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(sync.run_once().await.removed, 2);
    for srv in [&srv2, &srv3] {
        srv.with(|s| assert_eq!(s.zones.keys().collect::<Vec<_>>(), ["one.com"]));
    }

    // A test with the kept key; removing a server leaves its zones on it.
    let ns2_id = ns2["id"].as_str().unwrap();
    let (status, test) = e
        .call(
            Some(&root),
            "POST",
            &format!("{SERVERS}/{ns2_id}/test"),
            None,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{test}");
    assert_eq!(
        (test["ok"].as_bool(), test["version"].as_str()),
        (Some(true), Some("Mock DNS 1"))
    );
    let (status, body) = e
        .call(
            Some(&root),
            "DELETE",
            &format!("{SERVERS}/{ns2_id}"),
            None,
            true,
        )
        .await;
    assert_eq!(
        (status, body["name"].as_str()),
        (StatusCode::OK, Some("ns2 Frankfurt"))
    );
    assert!(srv2.with(|s| s.zones.contains_key("one.com")));
    let (_, list) = e.call(Some(&root), "GET", SERVERS, None, false).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(!list.to_string().contains("good-key"));
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn each_zone_on_each_cluster_server_is_checked_and_a_resync_puts_it_right(pool: PgPool) {
    const ZONES: &str = "/api/v1/admin/dns/cluster/zones";
    let e = env(&pool).await;
    // The name servers the sync and a resync both take from the settings.
    set_nameservers(&e, &pool, json!({"nameserver_1": "ns1.example.net"})).await;
    let (alice, _) = client(&pool, "alice", 10_000).await;
    let a = e.sign_in(alice).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    for name in ["one.com", "two.com"] {
        e.call(Some(&a), "POST", CLIENT, Some(domain(name)), true)
            .await;
    }
    let mut ids = Vec::new();
    for name in ["ns2", "ns3"] {
        let (status, body) = e
            .call(
                Some(&root),
                "POST",
                "/api/v1/admin/dns/servers",
                Some(json!({"name": name, "api_url": format!("http://{name}.test"), "api_key": "good-key"})),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        ids.push(body["id"].as_str().unwrap().to_owned());
    }
    let (srv2, srv3) = (
        e.cluster.server("http://ns2.test"),
        e.cluster.server("http://ns3.test"),
    );

    // Nothing pushed yet: every zone is missing everywhere.
    let (status, list) = e.call(Some(&root), "GET", ZONES, None, false).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        (list["total"].as_u64(), list["mismatched"].as_u64()),
        (Some(2), Some(2))
    );
    assert_eq!(list["servers"].as_array().unwrap().len(), 2);
    assert_eq!(list["items"][0]["servers"][0]["state"], "missing");

    // Pushed: all right, with the serial each server reported.
    sqlx::query("UPDATE dns_cluster SET enabled = true")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(e.cluster_sync(&pool).run_once().await.pushed, 4);
    let (_, list) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ZONES}?mismatch_only=true"),
            None,
            false,
        )
        .await;
    assert_eq!(
        (list["total"].as_u64(), list["mismatched"].as_u64()),
        (Some(0), Some(0)),
        "{list}"
    );
    let (_, list) = e.call(Some(&root), "GET", ZONES, None, false).await;
    let first = &list["items"][0]["servers"][0];
    assert_eq!(first["state"], "ok");
    assert_eq!(first["serial"].as_i64(), first["pushed_serial"].as_i64());

    // A serial changed by hand on one server, a zone lost on the other: both show.
    srv3.with(|s| {
        s.serials.insert("one.com".to_owned(), 999);
    });
    srv2.with(|s| {
        s.zones.remove("two.com");
    });
    let (_, list) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ZONES}?mismatch_only=true"),
            None,
            false,
        )
        .await;
    assert_eq!(list["total"], 2, "{list}");
    let state = |zone: usize, server: usize| {
        list["items"][zone]["servers"][server]["state"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        (state(0, 0), state(0, 1)),
        ("ok".to_owned(), "changed".to_owned())
    );
    assert_eq!(
        (state(1, 0), state(1, 1)),
        ("missing".to_owned(), "ok".to_owned())
    );
    let one = list["items"][0]["zone_id"].as_str().unwrap().to_owned();
    let two = list["items"][1]["zone_id"].as_str().unwrap().to_owned();

    // A server that does not answer: its zones are unknown, not wrong.
    srv2.fail_next(builtpanel_dns::DnsError::Unavailable("timed out".into()));
    let (_, list) = e
        .call(Some(&root), "GET", &format!("{ZONES}?q=one"), None, false)
        .await;
    assert_eq!(list["servers"][0]["reachable"], false);
    assert_eq!(list["items"][0]["servers"][0]["state"], "unknown");

    // Resync to one server, then to every server: everything is right again.
    let (status, done) = e
        .call(
            Some(&root),
            "POST",
            &format!("{ZONES}/resync"),
            Some(json!({"zone_ids": [one], "server_id": ids[1]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["pushed"], 1);
    let (_, done) = e
        .call(
            Some(&root),
            "POST",
            &format!("{ZONES}/resync"),
            Some(json!({"zone_ids": [two]})),
            true,
        )
        .await;
    assert_eq!(done["pushed"], 2, "{done}");
    assert!(srv2.with(|s| s.zones.contains_key("two.com")));
    let (_, list) = e.call(Some(&root), "GET", ZONES, None, false).await;
    assert_eq!(list["mismatched"], 0, "{list}");

    // Checks.
    let (status, _) = e
        .call(
            Some(&root),
            "POST",
            &format!("{ZONES}/resync"),
            Some(json!({"zone_ids": []})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = e.call(Some(&a), "GET", ZONES, None, false).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[sqlx::test(migrations = "../../../migrations")]
#[ignore = "needs PostgreSQL + Redis"]
async fn a_dns_only_zone_is_made_edited_by_id_and_taken_over_by_a_domain_of_its_account(
    pool: PgPool,
) {
    const ZONES: &str = "/api/v1/admin/dns/zones";
    const MINE: &str = "/api/v1/client/dns/zones";
    let e = env(&pool).await;
    let (alice, alice_tenant) = client(&pool, "alice", 10_000).await;
    let (bobby, bobby_tenant) = client(&pool, "bobby", 10_001).await;
    let a = e.sign_in(alice).await;
    let b = e.sign_in(bobby).await;
    let root = e
        .sign_in(account(&pool, "rootuser", &["super_admin"]).await)
        .await;
    sqlx::query("UPDATE nodes SET public_ip = '192.0.2.10'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, main) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("example.com")), true)
        .await;

    // Made from the template with the addresses given, not the node's; nothing else is made.
    let domains_before: i64 = sqlx::query_scalar("SELECT count(*) FROM domains")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (status, made) = e
        .call(
            Some(&root),
            "POST",
            ZONES,
            Some(json!({"name": "DnsOnly.org", "tenant_id": alice_tenant,
                        "ipv4": "192.0.2.50", "ipv6": "2001:db8::5"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["name"], "dnsonly.org");
    assert!(made["records"].as_u64().unwrap() > 0, "{made}");
    let zone = made["id"].as_str().unwrap().to_owned();
    let lines = zone_lines(&pool, "dnsonly.org").await;
    assert!(lines.contains(&"@ A 192.0.2.50".to_owned()), "{lines:?}");
    assert!(!lines.iter().any(|l| l.contains("192.0.2.10")), "{lines:?}");
    let domains_after: i64 = sqlx::query_scalar("SELECT count(*) FROM domains")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        domains_after, domains_before,
        "no domain, so no site or mail"
    );
    let (status, _) = e.call(Some(&root), "GET", ADMIN, None, false).await;
    assert_eq!(status, StatusCode::OK);

    // The list shows it as DNS-only, beside the zones of domains.
    let (_, all) = e.call(Some(&root), "GET", ZONES, None, false).await;
    let entry = |name: &str| {
        all["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name)
            .unwrap()
            .clone()
    };
    let only = entry("dnsonly.org");
    assert_eq!(
        (
            only["dns_only"].clone(),
            only["domain_id"].clone(),
            only["domain_kind"].clone(),
            only["username"].clone()
        ),
        (json!(true), Value::Null, Value::Null, json!("alice"))
    );
    assert_eq!(entry("example.com")["dns_only"], false);
    assert_eq!(entry("example.com")["domain_id"], main["id"]);

    // What is refused, and why.
    let refused = |body: Value| {
        let e = &e;
        let root = &root;
        async move { e.call(Some(root), "POST", ZONES, Some(body), true).await }
    };
    let (status, body) = refused(json!({"name": "other.org", "tenant_id": alice_tenant})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"][0]["field"], "ipv4");
    let (status, body) = refused(json!({"domain_id": main["id"], "name": "other.org"})).await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!("either_domain_or_name")
        )
    );
    let (status, body) =
        refused(json!({"name": "other.org", "tenant_id": alice_tenant, "ipv4": "not-an-ip"})).await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_address"))
    );
    for (name, tenant, want) in [
        ("example.com", alice_tenant, "domain_taken"),
        ("dnsonly.org", alice_tenant, "zone_exists"),
        ("shop.example.com", bobby_tenant, "domain_owned_by_other"),
        ("www.dnsonly.org", bobby_tenant, "domain_owned_by_other"),
    ] {
        let (status, body) =
            refused(json!({"name": name, "tenant_id": tenant, "ipv4": "192.0.2.60"})).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, want),
            "{name}: {body}"
        );
    }
    let (status, _) =
        refused(json!({"name": "other.org", "tenant_id": Uuid::nil(), "ipv4": "192.0.2.60"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    e.call(
        Some(&root),
        "POST",
        "/api/v1/admin/dns/blacklist",
        Some(json!({"names": "blocked.org", "reason": "test"})),
        true,
    )
    .await;
    let (status, body) =
        refused(json!({"name": "blocked.org", "tenant_id": alice_tenant, "ipv4": "192.0.2.60"}))
            .await;
    assert_eq!(
        (status, body["errors"][0]["code"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("domain_blocked"))
    );

    // Administrators edit its records by the zone's id.
    let records = format!("{ZONES}/{zone}/records");
    let (status, list) = e.call(Some(&root), "GET", &records, None, false).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["zone"]["name"], "dnsonly.org");
    let (status, added) = e
        .call(
            Some(&root),
            "POST",
            &records,
            Some(json!({"name": "mail", "type": "A", "content": "192.0.2.51"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    assert_eq!(added["fqdn"], "mail.dnsonly.org");
    let record = format!("{records}/{}", added["id"].as_str().unwrap());
    let (status, changed) = e
        .call(
            Some(&root),
            "PATCH",
            &record,
            Some(json!({"ttl": 600})),
            true,
        )
        .await;
    assert_eq!(
        (status, changed["ttl"].clone()),
        (StatusCode::OK, json!(600))
    );
    let (status, _) = e.call(Some(&root), "DELETE", &record, None, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ZONES}/{}/records", Uuid::nil()),
            None,
            false,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_logs
         WHERE action = 'dns.record_added' AND target_type = 'dns_zone' AND target_id = $1",
    )
    .bind(&zone)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // Its account sees it and edits it; another account does not.
    let (status, mine) = e.call(Some(&a), "GET", MINE, None, false).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(
        (
            mine["items"][0]["id"].clone(),
            mine["items"][0]["name"].clone()
        ),
        (json!(zone), json!("dnsonly.org"))
    );
    assert_eq!(
        mine["items"].as_array().unwrap().len(),
        1,
        "domain zones are not here"
    );
    let (_, theirs) = e.call(Some(&b), "GET", MINE, None, false).await;
    assert_eq!(theirs["items"], json!([]));
    let own = format!("{MINE}/{zone}/records");
    let (status, _) = e.call(Some(&b), "GET", &own, None, false).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = e
        .call(
            Some(&b),
            "POST",
            &own,
            Some(json!({"name": "x", "type": "A", "content": "192.0.2.66"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, kept) = e
        .call(
            Some(&a),
            "POST",
            &own,
            Some(json!({"name": "shop", "type": "A", "content": "192.0.2.52"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let (status, _) = e.call(Some(&a), "GET", &own, None, false).await;
    assert_eq!(status, StatusCode::OK);

    // Another account cannot add it as a domain; its own account takes the zone over.
    let (status, body) = e
        .call(Some(&b), "POST", CLIENT, Some(domain("dnsonly.org")), true)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "domain_taken")
    );
    let (status, adopted) = e
        .call(Some(&a), "POST", CLIENT, Some(domain("dnsonly.org")), true)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{adopted}");
    let (zone_after, domain_of_zone): (Uuid, Option<Uuid>) =
        sqlx::query_as("SELECT id, domain_id FROM dns_zones WHERE name = 'dnsonly.org'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(zone_after.to_string(), zone, "the same zone");
    assert_eq!(
        domain_of_zone.map(|d| d.to_string()),
        adopted["id"].as_str().map(str::to_owned)
    );
    assert!(
        zone_lines(&pool, "dnsonly.org")
            .await
            .contains(&"shop A 192.0.2.52".to_owned()),
        "the records made by hand are kept"
    );
    let (_, mine) = e.call(Some(&a), "GET", MINE, None, false).await;
    assert_eq!(mine["items"], json!([]));
    let (_, all) = e
        .call(
            Some(&root),
            "GET",
            &format!("{ZONES}?q=dnsonly"),
            None,
            false,
        )
        .await;
    assert_eq!(all["items"][0]["dns_only"], false);
}
