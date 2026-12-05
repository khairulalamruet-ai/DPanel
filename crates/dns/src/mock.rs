//! An in-memory DNS server for tests.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use builtpanel_domain::DnsRecord;

use secrecy::{ExposeSecret as _, SecretString};

use crate::{
    BoxFuture, DnsError, DnsProvider, ZoneSpec,
    dnssec::{DnsKey, KeyType, NewKey},
};

/// What the mock holds and what was asked of it.
#[derive(Debug, Default)]
pub struct State {
    /// Zones by name, with their records.
    pub zones: BTreeMap<String, Vec<DnsRecord>>,
    /// Name servers each zone was created with.
    pub nameservers: BTreeMap<String, Vec<String>>,
    /// Every call, as `kind zone`, in order.
    pub calls: Vec<String>,
    /// Errors to hand out, one per call, oldest first (then calls succeed).
    pub failures: Vec<DnsError>,
    /// DNSSEC keys by zone, with the private key each was made from.
    pub keys: BTreeMap<String, Vec<(DnsKey, String)>>,
    /// The last key id handed out.
    pub last_key_id: u64,
    /// SOA serials by zone: 1 when made, one more at every change of its records.
    pub serials: BTreeMap<String, u32>,
}

/// An in-memory [`DnsProvider`]; clones share the same state.
#[derive(Debug, Clone, Default)]
pub struct MockProvider {
    state: Arc<Mutex<State>>,
}

impl MockProvider {
    /// An empty server.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks at (and may change) the state.
    pub fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        // A test that panicked while holding the state must not hide the next one.
        f(&mut self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Makes the next call fail with `error`.
    pub fn fail_next(&self, error: DnsError) {
        self.with(|s| s.failures.push(error));
    }

    fn call(&self, kind: &str, zone: &str) -> Result<(), DnsError> {
        self.with(|s| {
            s.calls.push(format!("{kind} {zone}"));
            if s.failures.is_empty() {
                Ok(())
            } else {
                Err(s.failures.remove(0))
            }
        })
    }
}

impl DnsProvider for MockProvider {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn ensure_zone<'a>(&'a self, zone: &'a ZoneSpec) -> BoxFuture<'a, Result<(), DnsError>> {
        Box::pin(async move {
            self.call("ensure_zone", &zone.name)?;
            self.with(|s| {
                s.zones.entry(zone.name.clone()).or_default();
                s.nameservers
                    .entry(zone.name.clone())
                    .or_insert_with(|| zone.nameservers.clone());
            });
            Ok(())
        })
    }

    fn replace_records<'a>(
        &'a self,
        zone: &'a str,
        records: &'a [DnsRecord],
    ) -> BoxFuture<'a, Result<(), DnsError>> {
        Box::pin(async move {
            self.call("replace_records", zone)?;
            self.with(|s| match s.zones.get_mut(zone) {
                Some(held) => {
                    held.clear();
                    held.extend_from_slice(records);
                    *s.serials.entry(zone.to_owned()).or_insert(1) += 1;
                    Ok(())
                }
                None => Err(DnsError::Rejected(format!("no zone {zone}"))),
            })
        })
    }

    fn list_records<'a>(
        &'a self,
        zone: &'a str,
    ) -> BoxFuture<'a, Result<Option<Vec<DnsRecord>>, DnsError>> {
        Box::pin(async move {
            self.call("list_records", zone)?;
            Ok(self.with(|s| s.zones.get(zone).cloned()))
        })
    }

    fn delete_zone<'a>(&'a self, zone: &'a str) -> BoxFuture<'a, Result<(), DnsError>> {
        Box::pin(async move {
            self.call("delete_zone", zone)?;
            self.with(|s| {
                s.zones.remove(zone);
                s.nameservers.remove(zone);
                s.keys.remove(zone);
                s.serials.remove(zone);
            });
            Ok(())
        })
    }

    fn version(&self) -> BoxFuture<'_, Result<String, DnsError>> {
        Box::pin(async move {
            self.call("version", "")?;
            Ok("Mock DNS 1".to_owned())
        })
    }

    fn zone_serials(&self) -> BoxFuture<'_, Result<Vec<(String, u32)>, DnsError>> {
        Box::pin(async move {
            self.call("zone_serials", "")?;
            Ok(self.with(|s| {
                s.zones
                    .keys()
                    .map(|z| (z.clone(), s.serials.get(z).copied().unwrap_or(1)))
                    .collect()
            }))
        })
    }

    fn list_zones(&self) -> BoxFuture<'_, Result<Vec<String>, DnsError>> {
        Box::pin(async move {
            self.call("list_zones", "")?;
            Ok(self.with(|s| s.zones.keys().cloned().collect()))
        })
    }

    fn list_keys<'a>(&'a self, zone: &'a str) -> BoxFuture<'a, Result<Vec<DnsKey>, DnsError>> {
        Box::pin(async move {
            self.call("list_keys", zone)?;
            self.with(|s| {
                if !s.zones.contains_key(zone) {
                    return Err(DnsError::Rejected("no such zone".to_owned()));
                }
                Ok(s.keys
                    .get(zone)
                    .map(|k| k.iter().map(|(key, _)| key.clone()).collect())
                    .unwrap_or_default())
            })
        })
    }

    fn add_key<'a>(
        &'a self,
        zone: &'a str,
        key: &'a NewKey,
    ) -> BoxFuture<'a, Result<(DnsKey, SecretString), DnsError>> {
        Box::pin(async move {
            self.call("add_key", zone)?;
            self.with(|s| {
                if !s.zones.contains_key(zone) {
                    return Err(DnsError::Rejected("no such zone".to_owned()));
                }
                s.last_key_id += 1;
                let id = s.last_key_id;
                // The same private key gives the same public key, as on a real server.
                let private = key.private_key.as_ref().map_or_else(
                    || format!("mock-private-{zone}-{id}"),
                    |p| p.expose_secret().to_owned(),
                );
                let seed: u32 = private
                    .bytes()
                    .fold(7u32, |n, b| n.wrapping_mul(31).wrapping_add(u32::from(b)));
                let flags = if key.key_type == KeyType::Zsk {
                    256
                } else {
                    257
                };
                let dnskey = format!(
                    "{flags} 3 {} {}",
                    key.algorithm.number(),
                    mock_base64(&seed.to_be_bytes())
                );
                let key_tag = crate::dnssec::key_tag(&dnskey).unwrap_or_default();
                let ds = if key.key_type == KeyType::Zsk {
                    Vec::new()
                } else {
                    vec![format!(
                        "{key_tag} {} 2 {seed:064X}",
                        key.algorithm.number()
                    )]
                };
                let made = DnsKey {
                    id,
                    key_type: key.key_type,
                    algorithm: key.algorithm,
                    active: key.active,
                    key_tag,
                    dnskey,
                    ds,
                };
                s.keys
                    .entry(zone.to_owned())
                    .or_default()
                    .push((made.clone(), private.clone()));
                Ok((made, SecretString::from(private)))
            })
        })
    }

    fn set_key_active<'a>(
        &'a self,
        zone: &'a str,
        id: u64,
        active: bool,
    ) -> BoxFuture<'a, Result<(), DnsError>> {
        Box::pin(async move {
            self.call("set_key_active", zone)?;
            self.with(|s| {
                match s
                    .keys
                    .get_mut(zone)
                    .and_then(|k| k.iter_mut().find(|(key, _)| key.id == id))
                {
                    Some((key, _)) => {
                        key.active = active;
                        Ok(())
                    }
                    None => Err(DnsError::Rejected("no such key".to_owned())),
                }
            })
        })
    }

    fn delete_key<'a>(&'a self, zone: &'a str, id: u64) -> BoxFuture<'a, Result<(), DnsError>> {
        Box::pin(async move {
            self.call("delete_key", zone)?;
            self.with(|s| {
                if let Some(keys) = s.keys.get_mut(zone) {
                    keys.retain(|(key, _)| key.id != id);
                }
            });
            Ok(())
        })
    }
}

fn mock_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What a name will answer.
type Answers = BTreeMap<String, Result<Vec<String>, DnsError>>;

/// A resolver that answers from a table, for tests.
#[derive(Debug, Clone, Default)]
pub struct MockResolver {
    answers: Arc<Mutex<Answers>>,
    ds: Arc<Mutex<BTreeMap<String, Vec<u16>>>>,
}

impl MockResolver {
    /// A resolver that knows nothing (every name has no name servers).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// What `name` (without the final dot) will answer.
    pub fn answer(&self, name: &str, answer: Result<Vec<String>, DnsError>) {
        self.answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_owned(), answer);
    }

    /// The key tags of the DS records the parent of `name` (without the final dot) gives.
    pub fn answer_ds(&self, name: &str, key_tags: Vec<u16>) {
        self.ds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_owned(), key_tags);
    }
}

impl crate::resolver::NsResolver for MockResolver {
    fn lookup_ns<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Vec<String>, DnsError>> {
        Box::pin(async move {
            self.answers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(name.trim_end_matches('.'))
                .cloned()
                .unwrap_or(Ok(Vec::new()))
        })
    }

    fn lookup_ds_tags<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Vec<u16>, DnsError>> {
        Box::pin(async move {
            Ok(self
                .ds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(name.trim_end_matches('.'))
                .cloned()
                .unwrap_or_default())
        })
    }
}
