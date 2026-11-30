//! Notices and news for administrators (Server utilities).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/admin/notices` | `admin.settings.read` |
//! | POST | `/api/v1/admin/notices/dismiss` | `admin.settings.read` |
//! | GET | `/api/v1/admin/news?refresh=` | `admin.settings.read` |
//!
//! A notice is worked out when it is asked for: a node that is not online, a disk or memory that
//! is nearly full, a core service that is down, a node over its bandwidth alert level or allowance,
//! a newer release, no mail server. Each has a stable key (`disk_high:<node>`); an administrator
//! can put one away for some days, which only hides it for them. The news is the release notes of
//! the newest releases, read from the release site at most every six hours.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use builtpanel_database::sqlx;
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{Require, permissions::SettingsRead};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::update::{self, NewsItem, UpdateState};

/// A disk this full (percent) is a warning, and critical from [`DISK_CRITICAL`].
const DISK_WARNING: i64 = 85;
const DISK_CRITICAL: i64 = 95;
/// Memory this full (percent) is a warning.
const MEMORY_WARNING: i64 = 90;
/// How old a node's last reading may be to count.
const FRESH_MINUTES: i32 = 15;
/// How long the news is kept before the release site is asked again.
const NEWS_FOR: Duration = Duration::from_secs(6 * 3600);

/// Routes, with full paths.
pub fn router() -> Router<UpdateState> {
    Router::new()
        .route("/api/v1/admin/notices", get(list))
        .route("/api/v1/admin/notices/dismiss", post(dismiss))
        .route("/api/v1/admin/news", get(news))
}

/// Something an administrator should know.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Notice {
    /// Stable for the same situation (`disk_high:<node id>`): what a dismissal is about.
    pub key: String,
    /// `node_offline`, `node_draining`, `disk_high`, `memory_high`, `service_down`,
    /// `bandwidth_alert`, `bandwidth_over`, `update_available` or `smtp_missing`.
    pub kind: String,
    /// `info`, `warning` or `critical`.
    pub severity: String,
    /// The node it is about.
    pub node_id: Option<Uuid>,
    /// Its name.
    pub node_name: Option<String>,
    /// A share in percent (`disk_high`, `memory_high`), GB (`bandwidth_*`), or none.
    pub value: Option<i64>,
    /// The service (`service_down`) or the version (`update_available`).
    pub detail: Option<String>,
    /// The same in English, for logs and tools.
    pub text: String,
}

/// The notices.
#[derive(Debug, Serialize, ToSchema)]
pub struct NoticeList {
    /// The most serious first.
    pub items: Vec<Notice>,
    /// How many are put away by this administrator right now.
    pub dismissed: i64,
}

/// Put a notice away.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DismissRequest {
    /// The notice's key.
    pub key: String,
    /// For how many days, 1 to 90 (7 when left out).
    pub days: Option<i32>,
}

fn internal(err: impl Into<Box<dyn std::error::Error + Send + Sync + 'static>>) -> AppError {
    AppError::internal(err)
}

fn notice(
    key: String,
    kind: &str,
    severity: &str,
    node: Option<(Uuid, String)>,
    value: Option<i64>,
    detail: Option<String>,
    text: String,
) -> Notice {
    Notice {
        key,
        kind: kind.to_owned(),
        severity: severity.to_owned(),
        node_id: node.as_ref().map(|n| n.0),
        node_name: node.map(|n| n.1),
        value,
        detail,
        text,
    }
}

/// A node's bandwidth limits: id, name, allowance, alert level, told this month, the month's first
/// and last second.
type BandwidthRow = (Uuid, String, Option<i32>, Option<i32>, bool, i64, i64);

/// Every notice that holds now, before dismissals.
async fn gather(db: &sqlx::PgPool) -> Result<Vec<Notice>, sqlx::Error> {
    let mut out = Vec::new();
    let nodes: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, name, status FROM nodes WHERE status <> 'revoked' ORDER BY name",
    )
    .fetch_all(db)
    .await?;
    for (id, name, status) in &nodes {
        match status.as_str() {
            "offline" => out.push(notice(
                format!("node_offline:{id}"),
                "node_offline",
                "critical",
                Some((*id, name.clone())),
                None,
                None,
                format!("Node {name} is offline."),
            )),
            "draining" => out.push(notice(
                format!("node_draining:{id}"),
                "node_draining",
                "info",
                Some((*id, name.clone())),
                None,
                None,
                format!("Node {name} is being emptied (draining)."),
            )),
            _ => {}
        }
    }
    // The newest reading of each node, if it is recent.
    let readings: Vec<(Uuid, String, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT DISTINCT ON (u.node_id) u.node_id, n.name, u.disk_used_bytes, u.disk_total_bytes,
                u.memory_used_bytes, u.memory_total_bytes
         FROM node_usage_minute u JOIN nodes n ON n.id = u.node_id
         WHERE u.at > now() - make_interval(mins => $1) AND n.status <> 'revoked'
         ORDER BY u.node_id, u.at DESC",
    )
    .bind(FRESH_MINUTES)
    .fetch_all(db)
    .await?;
    for (id, name, disk_used, disk_total, mem_used, mem_total) in readings {
        let percent = |used: i64, total: i64| (total > 0).then(|| used.saturating_mul(100) / total);
        if let Some(p) = percent(disk_used, disk_total).filter(|p| *p >= DISK_WARNING) {
            out.push(notice(
                format!("disk_high:{id}"),
                "disk_high",
                if p >= DISK_CRITICAL {
                    "critical"
                } else {
                    "warning"
                },
                Some((id, name.clone())),
                Some(p),
                None,
                format!("The disk of node {name} is {p}% full."),
            ));
        }
        if let Some(p) = percent(mem_used, mem_total).filter(|p| *p >= MEMORY_WARNING) {
            out.push(notice(
                format!("memory_high:{id}"),
                "memory_high",
                "warning",
                Some((id, name.clone())),
                Some(p),
                None,
                format!("The memory of node {name} is {p}% in use."),
            ));
        }
    }
    let down: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT s.node_id, n.name, s.name, s.state FROM node_services s JOIN nodes n ON n.id = s.node_id
         WHERE s.state IN ('stopped', 'unreachable') AND n.status = 'online'
         ORDER BY n.name, s.name",
    )
    .fetch_all(db)
    .await?;
    for (id, node, service, state) in down {
        out.push(notice(
            format!("service_down:{id}:{service}"),
            "service_down",
            "critical",
            Some((id, node.clone())),
            None,
            Some(service.clone()),
            format!("The service {service} of node {node} is {state}."),
        ));
    }
    // Bandwidth: over the allowance this month, or told about the alert level this month.
    let bandwidth: Vec<BandwidthRow> = sqlx::query_as(
        "SELECT b.node_id, n.name, b.total_gb, b.alert_gb,
                b.alerted_month IS NOT DISTINCT FROM date_trunc('month', now() AT TIME ZONE 'UTC')::date,
                extract(epoch FROM date_trunc('month', now() AT TIME ZONE 'UTC'))::bigint,
                extract(epoch FROM date_trunc('month', now() AT TIME ZONE 'UTC') + interval '1 month')::bigint
         FROM node_bandwidth b JOIN nodes n ON n.id = b.node_id
         WHERE n.status <> 'revoked'",
    )
    .fetch_all(db)
    .await?;
    for (id, name, total_gb, alert_gb, alerted, first, end) in bandwidth {
        let over = match total_gb {
            Some(total) => {
                let used: i64 = builtpanel_database::usage::node_bandwidth_days(db, id, first, end)
                    .await?
                    .iter()
                    .map(|d| d.received.saturating_add(d.sent))
                    .sum();
                used >= i64::from(total).saturating_mul(1_000_000_000)
            }
            None => false,
        };
        if let (true, Some(total)) = (over, total_gb) {
            out.push(notice(
                format!("bandwidth_over:{id}"),
                "bandwidth_over",
                "critical",
                Some((id, name.clone())),
                Some(i64::from(total)),
                None,
                format!("Node {name} has used its monthly bandwidth of {total} GB."),
            ));
        } else if let (true, Some(alert)) = (alerted, alert_gb) {
            out.push(notice(
                format!("bandwidth_alert:{id}"),
                "bandwidth_alert",
                "warning",
                Some((id, name.clone())),
                Some(i64::from(alert)),
                None,
                format!("Node {name} passed its bandwidth alert level of {alert} GB this month."),
            ));
        }
    }
    if let Some(version) = update::cached_offer_version() {
        out.push(notice(
            format!("update_available:{version}"),
            "update_available",
            "info",
            None,
            None,
            Some(version.clone()),
            format!("Built Panel {version} is available."),
        ));
    }
    let smtp: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM notification_smtp WHERE enabled)")
            .fetch_one(db)
            .await?;
    if !smtp {
        out.push(notice(
            "smtp_missing".to_owned(),
            "smtp_missing",
            "info",
            None,
            None,
            None,
            "No mail server is set: the panel cannot send mail.".to_owned(),
        ));
    }
    let rank = |s: &str| match s {
        "critical" => 0,
        "warning" => 1,
        _ => 2,
    };
    out.sort_by_key(|n| rank(&n.severity));
    Ok(out)
}

/// What an administrator should know now: nodes, disks, services, bandwidth, updates, mail.
#[utoipa::path(
    get,
    path = "/api/v1/admin/notices",
    tag = "system",
    operation_id = "adminNotices",
    security(("session" = [])),
    responses(
        (status = 200, description = "The notices (without the ones put away)", body = NoticeList),
        (status = 403, description = "`permission_denied` (needs admin.settings.read)", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn list(
    State(state): State<UpdateState>,
    Require(who, _): Require<SettingsRead>,
) -> Result<Json<NoticeList>, AppError> {
    let all = gather(&state.db).await.map_err(internal)?;
    let hidden: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM notice_dismissals WHERE account_id = $1 AND until > now()",
    )
    .bind(who.account_id())
    .fetch_all(&state.db)
    .await
    .map_err(internal)?;
    let total = all.len();
    let items: Vec<Notice> = all
        .into_iter()
        .filter(|n| !hidden.contains(&n.key))
        .collect();
    Ok(Json(NoticeList {
        dismissed: i64::try_from(total - items.len()).unwrap_or(0),
        items,
    }))
}

/// Put a notice away for some days (only for the administrator who asks).
#[utoipa::path(
    post,
    path = "/api/v1/admin/notices/dismiss",
    tag = "system",
    operation_id = "adminDismissNotice",
    security(("session" = [])),
    params(("X-CSRF-Token" = String, Header, description = "The session's csrf_token")),
    request_body = DismissRequest,
    responses(
        (status = 204, description = "Put away"),
        (status = 403, description = "`permission_denied` (needs admin.settings.read) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A key or a number of days out of range", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn dismiss(
    State(state): State<UpdateState>,
    Require(who, _): Require<SettingsRead>,
    Json(body): Json<DismissRequest>,
) -> Result<StatusCode, AppError> {
    let days = body.days.unwrap_or(7);
    let key = body.key.trim();
    let mut errors = Vec::new();
    if key.is_empty()
        || key.len() > 200
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-' | b'.'))
    {
        errors.push(FieldError {
            field: "key".into(),
            code: "invalid".into(),
            message: "Not a notice's key.".into(),
        });
    }
    if !(1..=90).contains(&days) {
        errors.push(FieldError {
            field: "days".into(),
            code: "out_of_range".into(),
            message: "From 1 to 90 days.".into(),
        });
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    sqlx::query(
        "INSERT INTO notice_dismissals (account_id, key, until)
         VALUES ($1, $2, now() + make_interval(days => $3))
         ON CONFLICT (account_id, key) DO UPDATE SET until = EXCLUDED.until",
    )
    .bind(who.account_id())
    .bind(key)
    .bind(days)
    .execute(&state.db)
    .await
    .map_err(internal)?;
    sqlx::query("DELETE FROM notice_dismissals WHERE until < now()")
        .execute(&state.db)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Whether to ask the release site again now.
#[derive(Debug, Deserialize, IntoParams)]
pub struct NewsQuery {
    /// `true` reads the release site again instead of the copy of the last six hours.
    pub refresh: Option<bool>,
}

/// The news: the newest releases and their notes.
#[derive(Debug, Serialize, ToSchema)]
pub struct NewsList {
    /// Newest first.
    pub items: Vec<NewsItem>,
    /// The version this panel runs.
    pub current_version: String,
}

static NEWS: Mutex<Option<(Instant, Vec<NewsItem>)>> = Mutex::new(None);

/// The newest releases of Built Panel with their notes.
#[utoipa::path(
    get,
    path = "/api/v1/admin/news",
    tag = "system",
    operation_id = "adminNews",
    security(("session" = [])),
    params(NewsQuery),
    responses(
        (status = 200, description = "The releases", body = NewsList),
        (status = 403, description = "`permission_denied` (needs admin.settings.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "`release_site_unavailable`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn news(
    State(state): State<UpdateState>,
    _who: Require<SettingsRead>,
    Query(q): Query<NewsQuery>,
) -> Result<Json<NewsList>, AppError> {
    let kept = NEWS
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|(at, _)| at.elapsed() < NEWS_FOR && q.refresh != Some(true))
        .map(|(_, items)| items);
    let items = if let Some(items) = kept {
        items
    } else {
        let config = state.config.clone();
        let items = tokio::task::spawn_blocking(move || {
            update::fetch_news(&config.repo, config.token_file.as_deref())
        })
        .await
        .map_err(internal)?
        .map_err(|detail| AppError::unavailable("release_site_unavailable", detail))?;
        if let Ok(mut slot) = NEWS.lock() {
            *slot = Some((Instant::now(), items.clone()));
        }
        items
    };
    Ok(Json(NewsList {
        items,
        current_version: update::CURRENT_VERSION.to_owned(),
    }))
}
