//! API keys (T18.11).
//!
//! An account makes keys for itself, each limited to some of the API's operations (its
//! *tools*) and optionally to some addresses. A request that brings `Authorization: Bearer
//! bpk_...` passes the [`gate`]: the key must exist, be in date, be used from an allowed
//! address and cover the operation the request reaches; the request then acts as the key's
//! owner, whose roles still decide what it may do. A key is never in sudo mode, so whatever asks
//! for a fresh password stays out of its reach, and it can never manage keys.
//!
//! The same keys open the MCP endpoint ([`mcp`]), where the tools a key covers are offered to an
//! AI client; each call goes back through the API, and so through the gate, again.

pub mod catalog;
pub mod gate;
pub mod mcp;
pub mod store;

use std::sync::{Arc, OnceLock};

pub use catalog::{Area, Catalog, Tool};

static CATALOG: OnceLock<Arc<Catalog>> = OnceLock::new();
static ROUTER: OnceLock<axum::Router> = OnceLock::new();

/// Sets the tools, once, at start-up (from the API description).
pub fn set_catalog(catalog: Catalog) {
    let _ = CATALOG.set(Arc::new(catalog));
}

/// The tools (none before [`set_catalog`]).
#[must_use]
pub fn catalog() -> Arc<Catalog> {
    CATALOG.get().cloned().unwrap_or_default()
}

/// Sets the application the MCP endpoint hands tool calls to, once it is built.
pub fn set_router(router: axum::Router) {
    let _ = ROUTER.set(router);
}

pub(crate) fn router() -> Option<axum::Router> {
    ROUTER.get().cloned()
}

/// The areas of the API an account kind (`admin`, `reseller`, `client`) may have tools of.
#[must_use]
pub fn areas_for(kind: &str) -> Vec<Area> {
    match kind {
        "admin" => vec![Area::Admin, Area::Shared],
        "reseller" => vec![Area::Reseller, Area::Shared],
        _ => vec![Area::Client, Area::Shared],
    }
}

/// An account's kind, as text.
///
/// # Errors
/// Database errors.
pub async fn account_kind(pool: &sqlx::PgPool, account: uuid::Uuid) -> Result<String, sqlx::Error> {
    Ok(
        sqlx::query_scalar("SELECT kind::text FROM accounts WHERE id = $1")
            .bind(account)
            .fetch_optional(pool)
            .await?
            .unwrap_or_default(),
    )
}
