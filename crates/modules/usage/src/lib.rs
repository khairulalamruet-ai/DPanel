//! Usage charts (T10.10's API).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | GET | `/api/v1/client/usage?range=` | the owner |
//! | GET | `/api/v1/admin/usage/top?by=&range=&limit=` | `admin.users.read` |
//! | GET | `/api/v1/admin/usage/nodes/{id}?range=` | `admin.nodes.read` |
//! | GET | `/api/v1/admin/usage/nodes/{id}/bandwidth?month=` | `admin.nodes.read` |
//! | PUT | `/api/v1/admin/usage/nodes/{id}/bandwidth` | `admin.nodes.manage` |
//!
//! A node's bandwidth (Server utilities) is the traffic of its accounts, day by day (UTC), with a
//! monthly allowance and an alert level in GB; [`check_bandwidth_alerts`] tells the administrators
//! once a month when the alert level is reached.
//!
//! Ranges: `1h` (1-minute points), `24h` (5 minutes), `7d` (1 hour), `30d` (6 hours). CPU is
//! in thousandths of a CPU (1000 = one whole CPU), bytes are per point. The numbers come from
//! the node readings of `builtpanel_database::usage` (one a minute).

use axum::{
    Json, Router,
    extract::{FromRef, Path, Query, State},
    routing::get,
};
use builtpanel_database::{
    accounts::DbAccountKind,
    plans,
    sqlx::PgPool,
    tenants,
    usage::{self, Rank},
    users,
};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_kernel::Event;
use builtpanel_rbac::{
    Principal, Require,
    permissions::{NodesManage, NodesRead, UsersRead},
};
use builtpanel_session::SessionStore;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, OpenApi, ToSchema};
use uuid::Uuid;

/// The module's manifest.
pub const MANIFEST: &str = include_str!("../../../../modules/usage/module.toml");

/// What the module's handlers share.
#[derive(Clone)]
pub struct UsageState {
    /// Database pool.
    pub db: PgPool,
    /// Session store.
    pub sessions: SessionStore,
}

impl FromRef<UsageState> for PgPool {
    fn from_ref(s: &UsageState) -> Self {
        s.db.clone()
    }
}

impl FromRef<UsageState> for SessionStore {
    fn from_ref(s: &UsageState) -> Self {
        s.sessions.clone()
    }
}

/// Routes for hosting accounts.
pub fn client_router() -> Router<UsageState> {
    Router::new().route("/api/v1/client/usage", get(client_usage))
}

/// Routes for administrators.
pub fn admin_router() -> Router<UsageState> {
    Router::new()
        .route("/api/v1/admin/usage/top", get(admin_top))
        .route("/api/v1/admin/usage/nodes/{id}", get(admin_node))
        .route(
            "/api/v1/admin/usage/nodes/{id}/bandwidth",
            get(node_bandwidth).put(set_node_bandwidth),
        )
}

fn internal(err: impl Into<Box<dyn std::error::Error + Send + Sync + 'static>>) -> AppError {
    AppError::internal(err)
}

/// `(seconds back, seconds per point)` of a range name.
fn range(name: Option<&str>) -> Result<(i64, i64), AppError> {
    match name.unwrap_or("24h") {
        "1h" => Ok((3600, 60)),
        "24h" => Ok((86_400, 300)),
        "7d" => Ok((7 * 86_400, 3600)),
        "30d" => Ok((30 * 86_400, 6 * 3600)),
        _ => Err(AppError::validation(vec![FieldError::new(
            "range",
            "invalid",
            "1h, 24h, 7d or 30d.",
        )])),
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

/// Which range.
#[derive(Debug, Deserialize, IntoParams)]
pub struct RangeQuery {
    /// `1h`, `24h` (default), `7d` or `30d`.
    pub range: Option<String>,
}

/// One point of an account's usage.
#[derive(Debug, Serialize, ToSchema)]
pub struct UsagePoint {
    /// Start of the point (Unix seconds).
    pub at: i64,
    /// Average thousandths of a CPU.
    pub cpu_millis: i32,
    /// Average memory in use, in bytes.
    pub memory_bytes: i64,
    /// Most processes.
    pub pids: i32,
    /// Bytes received in the point.
    pub net_rx_bytes: i64,
    /// Bytes sent in the point.
    pub net_tx_bytes: i64,
    /// Bytes read from disk in the point.
    pub io_read_bytes: i64,
    /// Bytes written to disk in the point.
    pub io_write_bytes: i64,
}

/// What the plan allows (to draw the limit line).
#[derive(Debug, Serialize, ToSchema)]
pub struct UsageLimits {
    /// Thousandths of a CPU (`null`: no limit).
    pub cpu_millis: Option<i32>,
    /// Memory in bytes (`null`: no limit).
    pub memory_bytes: Option<i64>,
    /// Processes (`null`: no limit).
    pub pids: Option<i32>,
}

/// An account's usage.
#[derive(Debug, Serialize, ToSchema)]
pub struct UsageView {
    /// The range asked for.
    pub range: String,
    /// Seconds per point.
    pub step_seconds: i64,
    /// Oldest first (points with no reading are left out).
    pub points: Vec<UsagePoint>,
    /// The plan's limits.
    pub limits: UsageLimits,
}

/// The account's CPU, memory, network and disk use over time.
#[utoipa::path(
    get,
    path = "/api/v1/client/usage",
    tag = "usage",
    operation_id = "clientUsage",
    security(("session" = [])),
    params(RangeQuery),
    responses(
        (status = 200, description = "The usage", body = UsageView),
        (status = 403, description = "`client_only`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A range that is not one of the four", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn client_usage(
    State(state): State<UsageState>,
    who: Principal,
    Query(q): Query<RangeQuery>,
) -> Result<Json<UsageView>, AppError> {
    if who.kind != DbAccountKind::Client {
        return Err(AppError::forbidden(
            "client_only",
            "This is for hosting accounts.",
        ));
    }
    let (back, step) = range(q.range.as_deref())?;
    let user = users::get(&state.db, who.account_id())
        .await
        .map_err(internal)?;
    let owned = user.and_then(|u| u.tenant).ok_or_else(|| {
        AppError::conflict("no_hosting", "This account has no hosting account yet.")
    })?;
    let tenant = tenants::get(&state.db, owned.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::not_found("user"))?;
    let plan = plans::get(&state.db, tenant.plan_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal(std::io::Error::other("the plan of a tenant vanished")))?;
    let to = now() + 60;
    let points = usage::series(&state.db, tenant.id, to - back, to, step)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|p| UsagePoint {
            at: p.at,
            cpu_millis: p.cpu_millis,
            memory_bytes: p.memory_bytes,
            pids: p.pids,
            net_rx_bytes: p.net_rx_bytes,
            net_tx_bytes: p.net_tx_bytes,
            io_read_bytes: p.io_read_bytes,
            io_write_bytes: p.io_write_bytes,
        })
        .collect();
    Ok(Json(UsageView {
        range: q.range.unwrap_or_else(|| "24h".to_owned()),
        step_seconds: step,
        points,
        limits: UsageLimits {
            cpu_millis: plan.cpu_millis,
            memory_bytes: plan.memory_bytes,
            pids: plan.pids,
        },
    }))
}

/// Which ranking.
#[derive(Debug, Deserialize, IntoParams)]
pub struct TopQuery {
    /// `cpu` (default), `memory`, `network` or `io`.
    pub by: Option<String>,
    /// `1h`, `24h` (default), `7d` or `30d`.
    pub range: Option<String>,
    /// How many (1-100, default 10).
    pub limit: Option<i64>,
}

/// One ranked account.
#[derive(Debug, Serialize, ToSchema)]
pub struct TopItem {
    /// The account.
    pub tenant_id: Uuid,
    /// Its system name.
    pub username: String,
    /// Average thousandths of a CPU over the range.
    pub cpu_millis: i64,
    /// Average memory in bytes over the range.
    pub memory_bytes: i64,
    /// Network bytes (in and out) over the range.
    pub net_bytes: i64,
    /// Disk bytes (read and written) over the range.
    pub io_bytes: i64,
}

/// The ranking.
#[derive(Debug, Serialize, ToSchema)]
pub struct TopList {
    /// Most first.
    pub items: Vec<TopItem>,
}

/// The accounts that used most.
#[utoipa::path(
    get,
    path = "/api/v1/admin/usage/top",
    tag = "usage",
    operation_id = "adminUsageTop",
    security(("session" = [])),
    params(TopQuery),
    responses(
        (status = 200, description = "The ranking", body = TopList),
        (status = 403, description = "`permission_denied` (needs admin.users.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A ranking, range or count that is not usable", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_top(
    State(state): State<UsageState>,
    _who: Require<UsersRead>,
    Query(q): Query<TopQuery>,
) -> Result<Json<TopList>, AppError> {
    let (back, _) = range(q.range.as_deref())?;
    let by = match q.by.as_deref().unwrap_or("cpu") {
        "cpu" => Rank::Cpu,
        "memory" => Rank::Memory,
        "network" => Rank::Network,
        "io" => Rank::Io,
        _ => {
            return Err(AppError::validation(vec![FieldError::new(
                "by",
                "invalid",
                "cpu, memory, network or io.",
            )]));
        }
    };
    let limit = q.limit.unwrap_or(10);
    if !(1..=100).contains(&limit) {
        return Err(AppError::validation(vec![FieldError::new(
            "limit",
            "out_of_range",
            "Between 1 and 100.",
        )]));
    }
    let to = now() + 60;
    let items = usage::top(&state.db, to - back, to, by, limit)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|r| TopItem {
            tenant_id: r.tenant_id,
            username: r.username,
            cpu_millis: r.cpu_millis,
            memory_bytes: r.memory_bytes,
            net_bytes: r.net_bytes,
            io_bytes: r.io_bytes,
        })
        .collect();
    Ok(Json(TopList { items }))
}

/// One point of a node's usage.
#[derive(Debug, Serialize, ToSchema)]
pub struct NodePointView {
    /// Start of the point (Unix seconds).
    pub at: i64,
    /// Average thousandths of the node's CPU that were busy.
    pub cpu_busy_millis: i32,
    /// Average memory in use, in bytes.
    pub memory_used_bytes: i64,
    /// Memory of the node, in bytes.
    pub memory_total_bytes: i64,
    /// Average one-minute load times 100.
    pub load1_x100: i32,
    /// Disk bytes in use.
    pub disk_used_bytes: i64,
    /// Disk bytes in all.
    pub disk_total_bytes: i64,
    /// Running containers.
    pub containers: i32,
}

/// A node's usage.
#[derive(Debug, Serialize, ToSchema)]
pub struct NodeUsageView {
    /// Seconds per point.
    pub step_seconds: i64,
    /// Oldest first.
    pub points: Vec<NodePointView>,
}

/// A node's CPU, memory, load and disk over time (the last 30 days at most).
#[utoipa::path(
    get,
    path = "/api/v1/admin/usage/nodes/{id}",
    tag = "usage",
    operation_id = "adminNodeUsage",
    security(("session" = [])),
    params(("id" = Uuid, Path, description = "Node id"), RangeQuery),
    responses(
        (status = 200, description = "The usage", body = NodeUsageView),
        (status = 403, description = "`permission_denied` (needs admin.nodes.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A range that is not one of the four", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn admin_node(
    State(state): State<UsageState>,
    _who: Require<NodesRead>,
    Path(id): Path<Uuid>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<NodeUsageView>, AppError> {
    let (back, step) = range(q.range.as_deref())?;
    let to = now() + 60;
    let points = usage::node_series(&state.db, id, to - back, to, step)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|p| NodePointView {
            at: p.at,
            cpu_busy_millis: p.cpu_busy_millis,
            memory_used_bytes: p.memory_used_bytes,
            memory_total_bytes: p.memory_total_bytes,
            load1_x100: p.load1_x100,
            disk_used_bytes: p.disk_used_bytes,
            disk_total_bytes: p.disk_total_bytes,
            containers: p.containers,
        })
        .collect();
    Ok(Json(NodeUsageView {
        step_seconds: step,
        points,
    }))
}

// ------------------------------------------------------------------- bandwidth

/// Which month.
#[derive(Debug, Deserialize, IntoParams)]
pub struct MonthQuery {
    /// `YYYY-MM` (UTC); this month when left out.
    pub month: Option<String>,
}

/// A node's traffic in one month.
#[derive(Debug, Serialize, ToSchema)]
pub struct BandwidthView {
    /// `YYYY-MM`.
    pub month: String,
    /// One entry per day of the month (1 to 28..31), days without traffic included.
    pub days: Vec<BandwidthDayView>,
    /// What the accounts received in the month, in bytes.
    pub received_bytes: i64,
    /// What they sent, in bytes.
    pub sent_bytes: i64,
    /// The monthly allowance in GB (none: unlimited).
    pub total_gb: Option<i32>,
    /// The alert level in GB (none: no alert).
    pub alert_gb: Option<i32>,
}

/// One day.
#[derive(Debug, Serialize, ToSchema)]
pub struct BandwidthDayView {
    /// The day of the month.
    pub day: u32,
    /// Received, in bytes.
    pub received_bytes: i64,
    /// Sent, in bytes.
    pub sent_bytes: i64,
}

/// The allowance and the alert level.
#[derive(Debug, Deserialize, ToSchema)]
pub struct BandwidthLimitsRequest {
    /// The monthly allowance in GB, 1 to 100000000; none (or null) for unlimited.
    pub total_gb: Option<i32>,
    /// The alert level in GB, 1 to 100000000; none for no alert.
    pub alert_gb: Option<i32>,
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `(year, month)` of `YYYY-MM`, or of the current UTC month.
fn parse_month(text: Option<&str>) -> Result<(i64, u32), AppError> {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        let days = now().div_euclid(86_400);
        // Walk back from the next year to find the current month.
        let mut year = 1970 + days / 365 + 1;
        while days_from_civil(year, 1, 1) > days {
            year -= 1;
        }
        let mut month = 12;
        while days_from_civil(year, month, 1) > days {
            month -= 1;
        }
        return Ok((year, month));
    };
    let bad = || {
        AppError::validation(vec![FieldError {
            field: "month".into(),
            code: "invalid".into(),
            message: "The month must look like 2026-12.".into(),
        }])
    };
    let (y, m) = text.split_once('-').ok_or_else(bad)?;
    let year: i64 = y.parse().map_err(|_| bad())?;
    let month: u32 = m.parse().map_err(|_| bad())?;
    if !(2000..=9999).contains(&year) || !(1..=12).contains(&month) || y.len() != 4 || m.len() != 2
    {
        return Err(bad());
    }
    Ok((year, month))
}

/// A node's traffic day by day in a month (UTC), with its allowance and alert level.
#[utoipa::path(
    get,
    path = "/api/v1/admin/usage/nodes/{id}/bandwidth",
    tag = "usage",
    operation_id = "adminNodeBandwidth",
    security(("session" = [])),
    params(("id" = Uuid, Path, description = "Node id"), MonthQuery),
    responses(
        (status = 200, description = "The month", body = BandwidthView),
        (status = 403, description = "`permission_denied` (needs admin.nodes.read)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A month that is not `YYYY-MM`", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn node_bandwidth(
    State(state): State<UsageState>,
    _who: Require<NodesRead>,
    Path(id): Path<Uuid>,
    Query(q): Query<MonthQuery>,
) -> Result<Json<BandwidthView>, AppError> {
    let (year, month) = parse_month(q.month.as_deref())?;
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first = days_from_civil(year, month, 1);
    let days_in_month =
        u32::try_from(days_from_civil(next_year, next_month, 1) - first).unwrap_or(31);
    let found = usage::node_bandwidth_days(
        &state.db,
        id,
        first * 86_400,
        (first + i64::from(days_in_month)) * 86_400,
    )
    .await
    .map_err(internal)?;
    let days: Vec<BandwidthDayView> = (1..=days_in_month)
        .map(|d| {
            let at = (first + i64::from(d) - 1) * 86_400;
            let hit = found.iter().find(|f| f.day == at);
            BandwidthDayView {
                day: d,
                received_bytes: hit.map_or(0, |f| f.received),
                sent_bytes: hit.map_or(0, |f| f.sent),
            }
        })
        .collect();
    let limits = usage::bandwidth_limits(&state.db, id)
        .await
        .map_err(internal)?;
    Ok(Json(BandwidthView {
        month: format!("{year:04}-{month:02}"),
        received_bytes: days.iter().map(|d| d.received_bytes).sum(),
        sent_bytes: days.iter().map(|d| d.sent_bytes).sum(),
        days,
        total_gb: limits.total_gb,
        alert_gb: limits.alert_gb,
    }))
}

/// Set a node's monthly allowance and alert level (GB; leave one out for none).
#[utoipa::path(
    put,
    path = "/api/v1/admin/usage/nodes/{id}/bandwidth",
    tag = "usage",
    operation_id = "adminSetNodeBandwidth",
    security(("session" = [])),
    params(
        ("id" = Uuid, Path, description = "Node id"),
        ("X-CSRF-Token" = String, Header, description = "The session's csrf_token")
    ),
    request_body = BandwidthLimitsRequest,
    responses(
        (status = 204, description = "Set"),
        (status = 403, description = "`permission_denied` (needs admin.nodes.manage) or `csrf_failed`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such node", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A number out of range", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn set_node_bandwidth(
    State(state): State<UsageState>,
    _who: Require<NodesManage>,
    Path(id): Path<Uuid>,
    Json(body): Json<BandwidthLimitsRequest>,
) -> Result<axum::http::StatusCode, AppError> {
    let mut errors = Vec::new();
    for (field, value) in [("total_gb", body.total_gb), ("alert_gb", body.alert_gb)] {
        if value.is_some_and(|v| !(1..=100_000_000).contains(&v)) {
            errors.push(FieldError {
                field: field.into(),
                code: "out_of_range".into(),
                message: "A whole number of GB from 1 to 100000000, or empty.".into(),
            });
        }
    }
    if !errors.is_empty() {
        return Err(AppError::validation(errors));
    }
    let exists: bool = builtpanel_database::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM nodes WHERE id = $1)",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await
    .map_err(internal)?;
    if !exists {
        return Err(AppError::not_found("node"));
    }
    usage::set_bandwidth_limits(
        &state.db,
        id,
        usage::BandwidthLimits {
            total_gb: body.total_gb,
            alert_gb: body.alert_gb,
        },
    )
    .await
    .map_err(internal)?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Tells the administrators about each node whose traffic this month reached its alert level (once a
/// month per node). The panel runs it now and then.
///
/// # Errors
/// A sentence when the database fails.
pub async fn check_bandwidth_alerts(db: &PgPool) -> Result<usize, String> {
    let due = usage::bandwidth_alerts_due(db)
        .await
        .map_err(|e| e.to_string())?;
    let told = due.len();
    for alert in due {
        let mut tx = db.begin().await.map_err(|e| e.to_string())?;
        builtpanel_events::publish(
            &mut tx,
            &Event::NodeBandwidthAlert {
                node_id: alert.node_id,
                month: alert.month,
                used_bytes: alert.used_bytes,
                alert_gb: alert.alert_gb,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        usage::bandwidth_alerted(&mut tx, alert.node_id)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
    }
    Ok(told)
}

/// The module's OpenAPI document.
#[derive(OpenApi)]
#[openapi(
    paths(client_usage, admin_top, admin_node, node_bandwidth, set_node_bandwidth),
    components(schemas(
        UsageView, UsagePoint, UsageLimits, TopList, TopItem, NodeUsageView, NodePointView,
        BandwidthView, BandwidthDayView, BandwidthLimitsRequest
    )),
    tags((name = "usage", description = "Usage"))
)]
pub struct UsageApi;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod bandwidth_tests {
    use super::*;

    #[test]
    fn civil_days_and_months() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 12, 1) * 86_400, 1_796_083_200);
        assert_eq!(
            days_from_civil(2024, 3, 1) - days_from_civil(2024, 2, 1),
            29
        );
        assert_eq!(parse_month(Some("2026-02")).unwrap(), (2026, 2));
        for bad in ["2026-13", "26-01", "2026-1", "x", "2026-00"] {
            assert!(parse_month(Some(bad)).is_err(), "{bad}");
        }
        let (y, m) = parse_month(None).unwrap();
        let today = now().div_euclid(86_400);
        assert!(days_from_civil(y, m, 1) <= today);
        let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
        assert!(days_from_civil(ny, nm, 1) > today);
    }
}
