//! A mailbox's old mail, brought over from another panel (`import_mail`).
//!
//! The control plane has the mailbox's Maildir (as cPanel and Webuzo keep it) packed as a tar.gz.
//! The agent fetches it with the import's one-time token, checks its size and SHA-256, and puts
//! every message into the mailbox through the mail server's JMAP API, signed in as the mailbox
//! with the administrator's secret:
//!
//! | In the archive | Goes to |
//! |---|---|
//! | `cur/*`, `new/*` | the Inbox |
//! | `.Sent/cur/*` (and Sent Items, Sent Messages) | the server's Sent folder |
//! | `.Drafts`, `.Trash` (Deleted Items...), `.Junk` (spam...) | the server's own folder |
//! | `.Work.2024/cur/*` | a folder `Work` with `2024` in it, made when missing |
//!
//! A message keeps its marks (`:2,S` read, `R` answered, `F` flagged, `D` draft) and its time
//! (the Unix time a Maildir file name starts with). One that is already in the mailbox (same
//! `Message-ID`) is not put in again, so a repeated import adds nothing twice. The archive is only
//! read, never unpacked to disk, and its paths are only used to pick a folder: nothing is written
//! where a path says.

use std::{
    collections::{HashMap, HashSet},
    io::Read as _,
    path::Path,
    sync::Arc,
    time::Duration,
};

use builtpanel_node_protocol::{AgentError, ErrorCode, Operation, Output};
use serde_json::{Value, json};

use super::{mail, sqlimport, tenant::TenantContext};

/// The largest message put in; bigger ones are left out (and counted).
const MAX_MESSAGE: u64 = 64 * 1024 * 1024;
/// Messages imported per JMAP request.
const BATCH: usize = 25;
/// How long the whole import may take.
const MAX_DURATION: Duration = Duration::from_secs(6 * 3600);

fn invalid(m: &str) -> AgentError {
    AgentError::new(ErrorCode::InvalidArguments, m.to_owned())
}

fn failed(m: impl Into<String>) -> AgentError {
    AgentError::new(ErrorCode::Internal, m.into())
}

/// `import_mail`.
///
/// # Errors
/// [`AgentError`]: bad arguments, a download that is refused or broken, a file that does not
/// match its checksum, a mail server that is not there or refuses the login.
pub async fn import_mail(context: Arc<TenantContext>, op: Operation) -> Result<Output, AgentError> {
    let Operation::ImportMail {
        domain,
        local,
        import_id,
        url,
        size_bytes,
        sha256,
        token,
    } = op
    else {
        return Err(super::wrong_operation());
    };
    let domain = builtpanel_domain::Fqdn::parse(&domain.to_ascii_lowercase())
        .map_err(|_| invalid("not a domain name"))?
        .as_str()
        .to_owned();
    let local = mail::local_of(&local)?;
    let local_url = url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
        || url.starts_with("http://[::1]");
    if url.len() > 400
        || !url.is_ascii()
        || url.chars().any(|c| c.is_control() || c == ' ')
        || !(url.starts_with("https://") || local_url)
    {
        return Err(invalid("the download address is not usable"));
    }
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("the checksum is not 64 hex digits"));
    }
    let token = token
        .map(|t| t.0)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| invalid("the download needs its token"))?;
    let (port, auth) = mail::as_mailbox(&context, &format!("{local}@{domain}"))?;
    let dir = sqlimport::imports_dir(&context);
    std::fs::create_dir_all(&dir).map_err(|e| {
        failed(format!("cannot prepare the import directory: {}", e.kind())).retryable()
    })?;
    let path = dir.join(format!("{}.mail.tar.gz", import_id.simple()));
    let work = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || -> Result<Output, AgentError> {
            sqlimport::download(&url, &token, size_bytes, &path, import_id)?;
            let found = sqlimport::sha256_of(&path)
                .map_err(|e| failed(format!("cannot read the archive: {}", e.kind())))?;
            if found != sha256.to_ascii_lowercase() {
                let _ = std::fs::remove_file(&path);
                return Err(failed(
                    "the archive does not match its SHA-256: nothing was imported",
                ));
            }
            let api = Api::new(port, auth)?;
            let done = import_archive(&api, &path)?;
            Ok(Output::MailImported {
                messages: done.messages,
                folders: done.folders,
                skipped: done.skipped,
            })
        })
    };
    let result = match tokio::time::timeout(MAX_DURATION, work).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err(failed("the import was cancelled").retryable()),
        Err(_) => Err(failed("the import took longer than six hours")),
    };
    // The file is only kept while a retry may need it.
    if !matches!(&result, Err(e) if e.retryable) {
        let _ = std::fs::remove_file(&path);
    }
    result
}

// ------------------------------------------------------------------------------ JMAP

/// The mailbox's JMAP account, signed in as the mailbox.
struct Api {
    agent: ureq::Agent,
    port: u16,
    auth: String,
    account: String,
}

const USING: [&str; 2] = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"];

impl Api {
    fn new(port: u16, auth: String) -> Result<Self, AgentError> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(300)))
            .max_redirects(0)
            .build()
            .into();
        let mut resp = agent
            .get(format!("http://127.0.0.1:{port}/jmap/session"))
            .header("Authorization", &auth)
            .call()
            .map_err(|_| failed("the mail server is not reachable").retryable())?;
        if resp.status().as_u16() == 401 {
            return Err(failed(
                "the mail server refused to sign in as the mailbox (is it made yet?)",
            )
            .retryable());
        }
        let session: Value = resp
            .body_mut()
            .read_json()
            .map_err(|_| failed("the mail server's session is not understood"))?;
        let account = session["primaryAccounts"]["urn:ietf:params:jmap:mail"]
            .as_str()
            .ok_or_else(|| failed("the mailbox has no mail account on the server"))?
            .to_owned();
        Ok(Self {
            agent,
            port,
            auth,
            account,
        })
    }

    fn call(&self, method: &str, mut args: Value) -> Result<Value, AgentError> {
        args["accountId"] = json!(self.account);
        let body = json!({ "using": USING, "methodCalls": [[method, args, "c"]] });
        let mut resp = self
            .agent
            .post(format!("http://127.0.0.1:{}/jmap/", self.port))
            .header("Authorization", &self.auth)
            .send_json(&body)
            .map_err(|_| failed("the mail server is not reachable").retryable())?;
        if !resp.status().is_success() {
            return Err(failed(format!(
                "the mail server answered {method} with {}",
                resp.status().as_u16()
            ))
            .retryable());
        }
        let answer: Value = resp
            .body_mut()
            .with_config()
            .limit(64 * 1024 * 1024)
            .read_json()
            .map_err(|_| failed("the mail server's answer is not understood"))?;
        let first = &answer["methodResponses"][0];
        if first[0] == "error" {
            return Err(failed(format!(
                "the mail server refused {method} ({})",
                first[1]["type"].as_str().unwrap_or("error")
            )));
        }
        Ok(first[1].clone())
    }

    fn upload(&self, data: Vec<u8>) -> Result<String, AgentError> {
        let mut resp = self
            .agent
            .post(format!(
                "http://127.0.0.1:{}/jmap/upload/{}/",
                self.port, self.account
            ))
            .header("Authorization", &self.auth)
            .header("Content-Type", "message/rfc822")
            .send(&data[..])
            .map_err(|_| failed("the mail server is not reachable").retryable())?;
        if !resp.status().is_success() {
            return Err(failed(format!(
                "the mail server did not take a message ({})",
                resp.status().as_u16()
            )));
        }
        let v: Value = resp
            .body_mut()
            .read_json()
            .map_err(|_| failed("the mail server's answer is not understood"))?;
        v["blobId"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| failed("the mail server gave no blob id"))
    }
}

/// The mailbox's folders: by role, and by (parent, name).
struct Folders {
    by_role: HashMap<String, String>,
    by_name: HashMap<(Option<String>, String), String>,
    made: u64,
}

impl Folders {
    fn load(api: &Api) -> Result<Self, AgentError> {
        let got = api.call("Mailbox/get", json!({ "ids": null }))?;
        let mut by_role = HashMap::new();
        let mut by_name = HashMap::new();
        for b in got["list"].as_array().into_iter().flatten() {
            let Some(id) = b["id"].as_str() else { continue };
            if let Some(role) = b["role"].as_str() {
                by_role.insert(role.to_owned(), id.to_owned());
            }
            if let Some(name) = b["name"].as_str() {
                let parent = b["parentId"].as_str().map(str::to_owned);
                by_name.insert((parent, name.to_lowercase()), id.to_owned());
            }
        }
        if !by_role.contains_key("inbox") {
            return Err(failed("the mailbox has no Inbox on the server"));
        }
        Ok(Self {
            by_role,
            by_name,
            made: 0,
        })
    }

    /// The folder for a Maildir folder path (`[]` is the Inbox), made when missing.
    fn id_for(&mut self, api: &Api, path: &[String]) -> Result<String, AgentError> {
        if path.is_empty() {
            return Ok(self.by_role["inbox"].clone());
        }
        if path.len() == 1
            && let Some(role) = role_of(&path[0])
            && let Some(id) = self.by_role.get(role)
        {
            return Ok(id.clone());
        }
        let mut parent: Option<String> = None;
        for name in path {
            let key = (parent.clone(), name.to_lowercase());
            let id = if let Some(id) = self.by_name.get(&key) {
                id.clone()
            } else {
                let made = api.call(
                    "Mailbox/set",
                    json!({ "create": { "f": { "name": name, "parentId": parent } } }),
                )?;
                let id = made["created"]["f"]["id"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        let why = made["notCreated"]["f"]["type"].as_str().unwrap_or("error");
                        failed(format!("the mail server did not make a folder ({why})"))
                    })?;
                self.by_name.insert(key, id.clone());
                self.made += 1;
                id
            };
            parent = Some(id);
        }
        parent.ok_or_else(|| failed("no folder"))
    }
}

/// The server's own folder a Maildir folder of that name stands for.
fn role_of(name: &str) -> Option<&'static str> {
    match name.trim().to_lowercase().as_str() {
        "sent" | "sent items" | "sent messages" | "sent mail" => Some("sent"),
        "drafts" | "draft" => Some("drafts"),
        "trash" | "deleted items" | "deleted messages" | "deleted" | "bin" => Some("trash"),
        "junk" | "spam" | "junk mail" | "junk e-mail" | "bulk mail" => Some("junk"),
        _ => None,
    }
}

/// The Message-IDs already in the mailbox (so a repeated import adds nothing twice).
fn existing_ids(api: &Api) -> Result<HashSet<String>, AgentError> {
    let mut out = HashSet::new();
    let mut position = 0_u64;
    loop {
        let found = api.call("Email/query", json!({ "position": position, "limit": 500 }))?;
        let ids: Vec<Value> = found["ids"].as_array().cloned().unwrap_or_default();
        if ids.is_empty() {
            break;
        }
        let got = api.call(
            "Email/get",
            json!({ "ids": ids, "properties": ["messageId"] }),
        )?;
        for e in got["list"].as_array().into_iter().flatten() {
            for id in e["messageId"].as_array().into_iter().flatten() {
                if let Some(id) = id.as_str() {
                    out.insert(id.to_owned());
                }
            }
        }
        position += ids.len() as u64;
        if position > 2_000_000 {
            break;
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------------------ Maildir

/// Where a file of the archive belongs: its folder path, and the file name; `None` for what is
/// not a message (`tmp/`, the server's index files, folders).
fn place(path: &str) -> Option<(Vec<String>, String)> {
    let path = path.trim_start_matches("./");
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let (folder, rest) = match parts.as_slice() {
        [kind, file] => ("", (*kind, *file)),
        [folder, kind, file] if folder.starts_with('.') && folder.len() > 1 => {
            (*folder, (*kind, *file))
        }
        _ => return None,
    };
    let (kind, file) = rest;
    if !matches!(kind, "cur" | "new") || file.starts_with('.') || file.contains("dovecot") {
        return None;
    }
    let mut names: Vec<String> = folder
        .trim_start_matches('.')
        .split('.')
        .filter(|n| !n.is_empty())
        .map(decode_utf7)
        .collect();
    // Courier keeps folders under INBOX (`.INBOX.Sent`).
    if names
        .first()
        .is_some_and(|n| n.eq_ignore_ascii_case("inbox"))
    {
        names.remove(0);
    }
    Some((names, file.to_owned()))
}

/// IMAP's modified UTF-7 (`&AOQ-` is `ä`), as Maildir++ folder names are written.
fn decode_utf7(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('-') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let code = &after[..end];
        if code.is_empty() {
            out.push('&');
        } else {
            let mut bits = 0_u32;
            let mut n = 0;
            let mut units = Vec::new();
            for c in code.bytes() {
                let v = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b',' => 63,
                    _ => 0,
                };
                bits = (bits << 6) | u32::from(v);
                n += 6;
                if n >= 16 {
                    n -= 16;
                    units.push(u16::try_from((bits >> n) & 0xffff).unwrap_or(0));
                }
            }
            out.push_str(&String::from_utf16_lossy(&units));
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The JMAP keywords of a Maildir file name's flags (`...:2,FRS`).
fn keywords(file: &str) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    if let Some((_, flags)) = file.rsplit_once(":2,") {
        for (flag, word) in [
            ('S', "$seen"),
            ('R', "$answered"),
            ('F', "$flagged"),
            ('D', "$draft"),
        ] {
            if flags.contains(flag) {
                out.insert(word.to_owned(), json!(true));
            }
        }
    }
    out
}

/// The time a Maildir file name starts with (Unix seconds), when it is a sane one.
fn received_at(file: &str, mtime: u64) -> String {
    let lead: String = file.chars().take_while(char::is_ascii_digit).collect();
    let secs = lead
        .parse::<u64>()
        .ok()
        .filter(|s| (315_532_800..4_102_444_800).contains(s))
        .or(Some(mtime).filter(|m| *m > 0))
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        });
    rfc3339(secs)
}

fn rfc3339(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = i64::try_from(days).unwrap_or(0) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// The `Message-ID` of a message, as JMAP gives it (without `<>`).
fn message_id(raw: &[u8]) -> Option<String> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n"))
        .unwrap_or(raw.len().min(64 * 1024));
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let mut lines = head.lines().peekable();
    while let Some(line) = lines.next() {
        if line.len() >= 11
            && line.is_char_boundary(11)
            && line[..11].eq_ignore_ascii_case("message-id:")
        {
            let mut value = line[11..].to_owned();
            while lines
                .peek()
                .is_some_and(|l| l.starts_with(' ') || l.starts_with('\t'))
            {
                value.push_str(lines.next().unwrap_or_default());
            }
            let v = value.trim().trim_start_matches('<');
            let v = v.split('>').next().unwrap_or_default().trim();
            return (!v.is_empty()).then(|| v.to_owned());
        }
    }
    None
}

#[derive(Default)]
struct Done {
    messages: u64,
    folders: u64,
    skipped: u64,
}

struct Pending {
    blob: String,
    folder: String,
    keywords: serde_json::Map<String, Value>,
    received_at: String,
}

fn flush(api: &Api, pending: &mut Vec<Pending>, done: &mut Done) -> Result<(), AgentError> {
    if pending.is_empty() {
        return Ok(());
    }
    let mut emails = serde_json::Map::new();
    for (i, p) in pending.iter().enumerate() {
        emails.insert(
            format!("m{i}"),
            json!({
                "blobId": p.blob,
                "mailboxIds": { p.folder.clone(): true },
                "keywords": p.keywords,
                "receivedAt": p.received_at,
            }),
        );
    }
    let answer = api.call("Email/import", json!({ "emails": emails }))?;
    let made = answer["created"]
        .as_object()
        .map_or(0, serde_json::Map::len) as u64;
    let refused = answer["notCreated"]
        .as_object()
        .map_or(0, serde_json::Map::len) as u64;
    done.messages += made;
    done.skipped += refused;
    pending.clear();
    Ok(())
}

fn import_archive(api: &Api, path: &Path) -> Result<Done, AgentError> {
    let mut folders = Folders::load(api)?;
    let mut seen = existing_ids(api)?;
    let file = std::fs::File::open(path)
        .map_err(|e| failed(format!("cannot read the archive: {}", e.kind())))?;
    let mut archive =
        tar::Archive::new(flate2::read::GzDecoder::new(std::io::BufReader::new(file)));
    let entries = archive
        .entries()
        .map_err(|_| failed("the archive cannot be read"))?;
    let mut done = Done::default();
    let mut pending = Vec::new();
    for entry in entries {
        let mut entry = entry.map_err(|_| failed("the archive cannot be read"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let Some((folder_path, file)) = place(&name) else {
            continue;
        };
        let size = entry.header().size().unwrap_or(0);
        if size == 0 || size > MAX_MESSAGE {
            done.skipped += 1;
            continue;
        }
        let mtime = entry.header().mtime().unwrap_or(0);
        let mut raw = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        entry
            .read_to_end(&mut raw)
            .map_err(|_| failed("the archive cannot be read"))?;
        if let Some(id) = message_id(&raw)
            && !seen.insert(id)
        {
            continue;
        }
        let folder = folders.id_for(api, &folder_path)?;
        let blob = api.upload(raw)?;
        pending.push(Pending {
            blob,
            folder,
            keywords: keywords(&file),
            received_at: received_at(&file, mtime),
        });
        if pending.len() >= BATCH {
            flush(api, &mut pending, &mut done)?;
        }
    }
    flush(api, &mut pending, &mut done)?;
    done.folders = folders.made;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maildir_paths_become_folders() {
        assert_eq!(place("cur/1.M1:2,S"), Some((vec![], "1.M1:2,S".into())));
        assert_eq!(place("./new/2.M2"), Some((vec![], "2.M2".into())));
        assert_eq!(
            place(".Sent/cur/3:2,S"),
            Some((vec!["Sent".into()], "3:2,S".into()))
        );
        assert_eq!(
            place(".INBOX.Work.2024/cur/4"),
            Some((vec!["Work".into(), "2024".into()], "4".into()))
        );
        assert_eq!(
            place(".Entw&APw-rfe/cur/5"),
            Some((vec!["Entwürfe".into()], "5".into()))
        );
        for no in [
            "tmp/x",
            "cur",
            "dovecot.index",
            "cur/dovecot-uidlist",
            ".Sent/tmp/x",
            "a/b/c/d",
            "Sent/cur/x",
        ] {
            assert_eq!(place(no), None, "{no}");
        }
    }

    #[test]
    fn special_folders_are_the_servers_own() {
        assert_eq!(role_of("Sent Items"), Some("sent"));
        assert_eq!(role_of("spam"), Some("junk"));
        assert_eq!(role_of("Deleted Messages"), Some("trash"));
        assert_eq!(role_of("Work"), None);
    }

    #[test]
    fn flags_and_times_are_read_from_the_name() {
        let k = keywords("1700000000.M1P2.host,S=10:2,FRS");
        assert!(
            k.contains_key("$seen") && k.contains_key("$answered") && k.contains_key("$flagged")
        );
        assert!(!k.contains_key("$draft"));
        assert!(keywords("1700000000.M1").is_empty());
        assert_eq!(received_at("1700000000.M1", 0), "2023-11-14T22:13:20Z");
        assert_eq!(received_at("abc", 86_400), "1970-01-02T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn message_ids_are_read_from_the_head() {
        assert_eq!(
            message_id(
                b"Subject: x\r\nMessage-ID:\r\n <a1@b.example>\r\n\r\nbody Message-ID: <no>"
            )
            .as_deref(),
            Some("a1@b.example")
        );
        assert_eq!(
            message_id(b"message-id: <z@y>\n\nx").as_deref(),
            Some("z@y")
        );
        assert_eq!(message_id(b"Subject: none\r\n\r\n"), None);
    }
}
