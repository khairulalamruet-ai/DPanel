//! `read_tls_log`: what the web server did or failed to do about certificates.
//!
//! The agent has the web server (Caddy) keep a log of its own for this, JSON lines from its `tls`
//! loggers without the handshakes (see [`crate::web::WebContext::use_tls_log`]). Only the end of
//! the file is read, and only the newest entries are kept, as for the firewall's log.

use std::{collections::VecDeque, sync::Arc};

use builtpanel_node_protocol::{
    AgentError, ErrorCode, MAX_TLS_LOG_ENTRIES, Operation, Output, TlsLogEntry,
};
use serde_json::Value;

use crate::web::WebContext;

/// The longest line read; longer ones are skipped.
const MAX_LINE: usize = 64 * 1024;
/// Longest text kept of a message.
const MAX_MESSAGE: usize = 200;
/// Longest text kept of an error.
const MAX_ERROR: usize = 500;

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The time of an entry in Unix milliseconds: Caddy's JSON encoder writes seconds with a
/// fraction (the agent's logger keeps its default time format).
fn time_of(ts: &Value) -> Option<i64> {
    let seconds = ts.as_f64()?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a time in milliseconds fits an i64"
    )]
    let ms = (seconds * 1000.0).round() as i64;
    Some(ms)
}

/// The name an entry is about: Caddy says `identifier` for one, `identifiers` or `subjects`
/// for several (the first is taken).
fn host_of(doc: &Value) -> Option<String> {
    let one = doc.get("identifier").and_then(Value::as_str).or_else(|| {
        ["identifiers", "subjects"].iter().find_map(|k| {
            doc.get(*k)
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
        })
    })?;
    let host = one.trim().to_ascii_lowercase();
    (!host.is_empty() && host.len() <= 253).then_some(host)
}

/// Reads one log line; `None` for a line that is not one.
pub(crate) fn parse(line: &str) -> Option<TlsLogEntry> {
    let doc: Value = serde_json::from_str(line.trim()).ok()?;
    let level = doc.get("level")?.as_str()?.to_ascii_lowercase();
    let logger = doc.get("logger").and_then(Value::as_str).unwrap_or("tls");
    Some(TlsLogEntry {
        at_ms: time_of(doc.get("ts")?)?,
        level: cut(&level, 16),
        logger: cut(logger, 64),
        host: host_of(&doc),
        message: cut(
            doc.get("msg").and_then(Value::as_str).unwrap_or(""),
            MAX_MESSAGE,
        ),
        error: doc
            .get("error")
            .and_then(Value::as_str)
            .map(|e| cut(e, MAX_ERROR)),
    })
}

/// The newest `limit` entries of `lines` (oldest first) about `host` (any, if `None`) since
/// `since_ms`, newest first, and whether more were there.
pub(crate) fn newest(
    lines: impl Iterator<Item = String>,
    host: Option<&str>,
    since_ms: i64,
    limit: usize,
) -> (Vec<TlsLogEntry>, bool) {
    let mut kept = VecDeque::with_capacity(limit.min(1024));
    let mut dropped = false;
    for line in lines {
        let Some(entry) = parse(&line) else { continue };
        if entry.at_ms < since_ms || host.is_some_and(|h| entry.host.as_deref() != Some(h)) {
            continue;
        }
        if kept.len() == limit {
            kept.pop_front();
            dropped = true;
        }
        kept.push_back(entry);
    }
    (kept.into_iter().rev().collect(), dropped)
}

/// `read_tls_log`.
///
/// # Errors
/// [`AgentError`]: bad arguments (not retryable), or the log cannot be read.
pub async fn read_tls_log(context: Arc<WebContext>, op: Operation) -> Result<Output, AgentError> {
    let Operation::ReadTlsLog {
        host,
        since_ms,
        limit,
    } = op
    else {
        return Err(crate::ops::wrong_operation());
    };
    if since_ms < 0
        || !(1..=MAX_TLS_LOG_ENTRIES).contains(&limit)
        || host.as_ref().is_some_and(|h| h.is_empty() || h.len() > 253)
    {
        return Err(AgentError::new(
            ErrorCode::InvalidArguments,
            "the time, the number of entries or the name is out of range".to_owned(),
        ));
    }
    let unavailable = Output::TlsLog {
        available: false,
        entries: Vec::new(),
        partial: false,
    };
    let Some(path) = context.tls_log_path() else {
        return Ok(unavailable);
    };
    // Nothing logged yet: the web server makes the file on its first entry.
    let Some((text, cut)) = crate::wafevents::read_tail(path, "the TLS log").await? else {
        return Ok(Output::TlsLog {
            available: true,
            entries: Vec::new(),
            partial: false,
        });
    };
    let mut lines = text.lines();
    if cut {
        lines.next();
    }
    let host = host.map(|h| h.to_ascii_lowercase());
    let (entries, dropped) = newest(
        lines.filter(|l| l.len() <= MAX_LINE).map(str::to_owned),
        host.as_deref(),
        since_ms,
        usize::try_from(limit).unwrap_or(usize::MAX),
    );
    Ok(Output::TlsLog {
        available: true,
        entries,
        partial: dropped || cut,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = r#"{"level":"info","ts":1733000000.5,"logger":"tls.obtain","msg":"acquiring lock","identifier":"a.example.com"}
{"level":"error","ts":1733000001.25,"logger":"tls.obtain","msg":"could not get certificate from issuer","identifier":"b.example.com","issuer":"acme-v02.api.letsencrypt.org-directory","error":"HTTP 400 urn:ietf:params:acme:error:dns"}
not json
{"level":"info","ts":1733000002,"logger":"tls.obtain","msg":"certificate obtained successfully","identifier":"a.example.com"}
{"level":"info","ts":1733000003,"logger":"tls.cache.maintenance","msg":"certificate expires soon; queuing for renewal","identifiers":["C.example.com"]}
{"level":"info","ts":1733000004,"logger":"tls","msg":"cleaning storage unit"}
{"level":"info","ts":"2024-12-01T00:00:05Z","logger":"tls","msg":"a text time is not read"}
"#;

    fn lines() -> impl Iterator<Item = String> {
        LOG.lines().map(str::to_owned)
    }

    #[test]
    fn entries_are_read_with_their_name_error_and_time() {
        let (all, more) = newest(lines(), None, 0, 100);
        assert!(!more);
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].message, "cleaning storage unit");
        assert_eq!(all[0].at_ms, 1_733_000_004_000);
        assert_eq!(all[0].host, None);
        assert_eq!(all[1].host.as_deref(), Some("c.example.com"));
        let failed = &all[3];
        assert_eq!(failed.level, "error");
        assert_eq!(failed.at_ms, 1_733_000_001_250);
        assert_eq!(failed.host.as_deref(), Some("b.example.com"));
        assert!(
            failed
                .error
                .as_deref()
                .is_some_and(|e| e.contains("acme:error:dns"))
        );
        assert_eq!(all[4].at_ms, 1_733_000_000_500);
    }

    #[test]
    fn one_name_a_time_and_a_limit_narrow_it() {
        let (mine, more) = newest(lines(), Some("a.example.com"), 0, 100);
        assert!(!more);
        assert_eq!(mine.len(), 2);
        assert_eq!(mine[0].message, "certificate obtained successfully");
        let (recent, _) = newest(lines(), None, 1_733_000_002_000, 100);
        assert_eq!(recent.len(), 3);
        let (two, more) = newest(lines(), None, 0, 2);
        assert!(more);
        assert_eq!(two.len(), 2);
        assert_eq!(two[1].logger, "tls.cache.maintenance");
    }
}
