//! The database studio (Tabularis web) for real: a tenant's MariaDB and PostgreSQL databases,
//! the studio container, the sign-in gate and the temporary accounts. Ignored by default; needs
//! the login user's rootless Docker and the network (the studio image is pulled).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use builtpanel_docker_manager::{DockerManager, Name};
use builtpanel_domain::TenantUsername;
use builtpanel_node_agent::{
    ops::{
        dbroute::{allow_tenant_databases, create_database},
        tabularis,
        tenant::TenantContext,
    },
    studiogate,
};
use builtpanel_node_protocol::{DbEngine, ErrorCode, Operation, Output};
use builtpanel_tenant_stack::network_name;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

fn docker_socket() -> PathBuf {
    if let Some(path) = std::env::var_os("BUILTPANEL_TEST_DOCKER_SOCKET") {
        return PathBuf::from(path);
    }
    let uid = std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1).map(str::to_owned))
        .unwrap();
    PathBuf::from(format!("/run/user/{uid}/docker.sock"))
}

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

const HOST: &str = "studio.example.com";

/// One request to the studio container, as the web server sends it after the gate said yes.
fn call(
    agent: &ureq::Agent,
    port: u16,
    method: &str,
    path: &str,
    gate: &BTreeMap<String, String>,
    session: &mut Option<(String, String)>,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let url = format!("http://127.0.0.1:{port}{path}");
    let mut headers: Vec<(String, String)> = vec![
        ("Host".into(), HOST.into()),
        ("Origin".into(), format!("https://{HOST}")),
    ];
    headers.extend(gate.iter().map(|(k, v)| (k.clone(), v.clone())));
    if let Some((cookie, csrf)) = session.as_ref() {
        headers.push(("Cookie".into(), cookie.clone()));
        headers.push(("X-Tabularis-CSRF".into(), csrf.clone()));
    }
    let response = if method == "POST" {
        let mut r = agent.post(&url);
        for (k, v) in &headers {
            r = r.header(k, v);
        }
        r.header("Content-Type", "application/json")
            .send(body.unwrap_or(serde_json::json!({})).to_string())
    } else {
        let mut r = agent.get(&url);
        for (k, v) in &headers {
            r = r.header(k, v);
        }
        r.call()
    }
    .unwrap();
    let status = response.status().as_u16();
    if session.is_none()
        && let Some(cookie) = response.headers().get("set-cookie")
    {
        let cookie = cookie
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        *session = Some((cookie, String::new()));
    }
    let text = response.into_body().read_to_string().unwrap_or_default();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
#[ignore = "needs rootless Docker and the network (see the file header)"]
async fn a_tenant_opens_its_databases_in_the_studio_through_the_gate_once() {
    let socket = docker_socket();
    if !socket.exists() {
        eprintln!("skipped: no Docker at {}", socket.display());
        return;
    }
    let docker = DockerManager::connect(&socket).unwrap();
    let pid = std::process::id();
    let tenant = TenantUsername::parse(&format!("st{pid}x")).unwrap();
    let t = tenant.as_str().to_owned();
    // The node's database servers are made for this test's state folder.
    for name in ["bp-db", "bp-pg"] {
        let _ = docker.remove(&Name::parse(name).unwrap(), true).await;
    }
    for volume in ["bp-db-data", "bp-pg-data", "bp-pg-conf"] {
        let _ = docker.remove_volume(&Name::parse(volume).unwrap()).await;
    }
    let studio = tabularis::container_name(&tenant).unwrap();
    let _ = docker.remove(&studio, true).await;
    docker
        .ensure_network(&network_name(&tenant).unwrap(), false)
        .await
        .unwrap();
    let root = std::env::temp_dir().join(format!("bp-tabularis-live-{pid}"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let context = Arc::new(TenantContext {
        helper_socket: "/nonexistent".into(),
        tenants_root: "/nonexistent".into(),
        docker: docker.clone(),
        vhosts_root: root.join("vhosts"),
    });
    let (my, pg) = (format!("{t}_shop"), format!("{t}_report"));
    for (engine, name) in [(DbEngine::Mysql, &my), (DbEngine::Postgres, &pg)] {
        allow_tenant_databases(
            context.clone(),
            Operation::AllowTenantDatabases {
                username: t.clone(),
                engine,
            },
        )
        .await
        .unwrap();
        create_database(
            context.clone(),
            Operation::CreateDatabase {
                name: name.clone(),
                engine,
                dedicated: None,
            },
        )
        .await
        .unwrap();
    }

    let open = |token: &str, user: &str, minutes: u32| Operation::OpenStudio {
        username: t.clone(),
        host: HOST.into(),
        session_id: Uuid::now_v7(),
        token_hash: hash(token),
        session_minutes: minutes,
        user: user.into(),
        mysql: vec![my.clone()],
        postgres: vec![pg.clone()],
    };
    // Bad arguments change nothing.
    for bad in [
        open("x", "alice", 3),
        open("x", "a b\r\nX-Evil: 1", 60),
        Operation::OpenStudio {
            username: t.clone(),
            host: "not a host".into(),
            session_id: Uuid::now_v7(),
            token_hash: hash("x"),
            session_minutes: 60,
            user: "alice".into(),
            mysql: vec![],
            postgres: vec![],
        },
    ] {
        let e = tabularis::open_studio(context.clone(), bad)
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArguments, "{e:?}");
    }
    assert!(docker.inspect(&studio).await.is_err());

    // Opened: the studio runs, and the link is kept for the gate.
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let opened = tabularis::open_studio(context.clone(), open(&token, &t, 30))
        .await
        .unwrap();
    let Output::StudioOpened { path, .. } = opened else {
        panic!("{opened:?}");
    };
    assert_eq!(path, format!("/{t}/"));
    assert_eq!(
        tabularis::tenants(&context.vhosts_root),
        std::slice::from_ref(&t)
    );
    let info = docker.inspect(&studio).await.unwrap();
    assert!(info.running);
    let port = info
        .published
        .iter()
        .find(|p| p.container_port == tabularis::PORT && p.host_ip.is_loopback())
        .unwrap()
        .host_port;

    // The gate: the link signs in once, as a cookie for this tenant's path only.
    let vh = &context.vhosts_root;
    let first = studiogate::answer(vh, &format!("/{t}/?bpsignon={token}"), None).unwrap();
    assert!(first.starts_with("HTTP/1.1 302"), "{first}");
    assert!(first.contains(&format!("Path=/{t}/;")), "{first}");
    let cookie = first
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let again = studiogate::answer(vh, &format!("/{t}/?bpsignon={token}"), None).unwrap();
    assert!(
        again.starts_with("HTTP/1.1 403"),
        "the link works once: {again}"
    );
    assert!(
        studiogate::answer(vh, &format!("/{t}/"), None)
            .unwrap()
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        studiogate::answer(vh, "/someoneelse/", Some(&cookie))
            .unwrap()
            .starts_with("HTTP/1.1 403")
    );
    let ok = studiogate::answer(vh, &format!("/{t}/api/v1/session"), Some(&cookie)).unwrap();
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    let gate: BTreeMap<String, String> = ok
        .lines()
        .filter_map(|l| l.split_once(": "))
        .filter(|(k, _)| k.starts_with("X-Tabularis-"))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    assert_eq!(gate.get("X-Tabularis-User"), Some(&t));

    // The studio, as the web server reaches it: no gate headers, no entry.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let mut none = None;
    let (status, _) = call(
        &agent,
        port,
        "GET",
        "/api/v1/session",
        &BTreeMap::new(),
        &mut none,
        None,
    );
    assert_eq!(status, 401);
    // With them: signed in, and both databases are there to open, with their tables.
    let mut session = None;
    let (status, me) = call(
        &agent,
        port,
        "GET",
        "/api/v1/session",
        &gate,
        &mut session,
        None,
    );
    assert_eq!(status, 200, "{me}");
    let csrf = me["csrfToken"].as_str().unwrap().to_owned();
    session.as_mut().unwrap().1 = csrf;
    let (status, list) = call(
        &agent,
        port,
        "POST",
        "/api/v1/rpc/get_connections",
        &gate,
        &mut session,
        Some(serde_json::json!({})),
    );
    assert_eq!(status, 200, "{list}");
    let ids: Vec<String> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect();
    let want_my = format!("provisioned-mysql-{my}");
    let want_pg = format!("provisioned-postgres-{pg}");
    assert!(ids.contains(&want_my) && ids.contains(&want_pg), "{ids:?}");
    assert!(
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["params"]["password"].is_null()),
        "the studio never shows a password: {list}"
    );
    for (id, database) in [(&want_my, &my), (&want_pg, &pg)] {
        let (status, tables) = call(
            &agent,
            port,
            "POST",
            "/api/v1/rpc/get_tables",
            &gate,
            &mut session,
            Some(serde_json::json!({"connectionId": id, "database": database})),
        );
        assert_eq!(status, 200, "{id}: {tables}");
        assert_eq!(tables["ok"], true, "{id}: {tables}");
    }
    // The tenant cannot change a connection it was given.
    let (status, refused) = call(
        &agent,
        port,
        "POST",
        "/api/v1/rpc/save_connection",
        &gate,
        &mut session,
        Some(serde_json::json!({"name": "x"})),
    );
    assert_eq!(status, 403, "{refused}");

    // Opened again (a new session): the same container, the connections replaced, and a
    // database that is gone is taken away.
    let token2 = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let mut op = open(&token2, &t, 5);
    if let Operation::OpenStudio { postgres, .. } = &mut op {
        postgres.clear();
    }
    tabularis::open_studio(context.clone(), op).await.unwrap();
    let mut session = None;
    let (_, me) = call(
        &agent,
        port,
        "GET",
        "/api/v1/session",
        &gate,
        &mut session,
        None,
    );
    session.as_mut().unwrap().1 = me["csrfToken"].as_str().unwrap().to_owned();
    let (_, list) = call(
        &agent,
        port,
        "POST",
        "/api/v1/rpc/get_connections",
        &gate,
        &mut session,
        Some(serde_json::json!({})),
    );
    let ids: Vec<&str> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [want_my.as_str()], "{list}");

    // The sweep drops the accounts whose time is up (made due here).
    let accounts = tabularis::base(vh).join("accounts");
    for item in std::fs::read_dir(&accounts).unwrap().flatten() {
        std::fs::write(item.path(), "0").unwrap();
    }
    tabularis::sweep(&context).await;
    assert_eq!(std::fs::read_dir(&accounts).unwrap().count(), 0);

    let _ = docker.remove(&studio, true).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = std::fs::remove_dir_all(&root);
}
