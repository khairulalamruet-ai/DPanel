//! DNSSEC keys of a zone (T21.08): what the panel asks a DNS server for, and the key tag of a
//! DNSKEY record.

use secrecy::SecretString;

/// What a key signs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyType {
    /// Signs the zone's keys (its DS goes to the parent).
    Ksk,
    /// Signs the zone's records.
    Zsk,
    /// Does both.
    Csk,
}

impl KeyType {
    /// `ksk`, `zsk` or `csk`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ksk => "ksk",
            Self::Zsk => "zsk",
            Self::Csk => "csk",
        }
    }

    /// From `ksk`, `zsk` or `csk` (any case).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "ksk" => Some(Self::Ksk),
            "zsk" => Some(Self::Zsk),
            "csk" => Some(Self::Csk),
            _ => None,
        }
    }
}

/// The signing algorithms offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    /// 8.
    RsaSha256,
    /// 10.
    RsaSha512,
    /// 13, the default.
    EcdsaP256Sha256,
    /// 14.
    EcdsaP384Sha384,
}

impl Algorithm {
    /// The name DNS servers use (`ECDSAP256SHA256`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RsaSha256 => "RSASHA256",
            Self::RsaSha512 => "RSASHA512",
            Self::EcdsaP256Sha256 => "ECDSAP256SHA256",
            Self::EcdsaP384Sha384 => "ECDSAP384SHA384",
        }
    }

    /// The number in DNSKEY and DS records.
    #[must_use]
    pub fn number(self) -> u8 {
        match self {
            Self::RsaSha256 => 8,
            Self::RsaSha512 => 10,
            Self::EcdsaP256Sha256 => 13,
            Self::EcdsaP384Sha384 => 14,
        }
    }

    /// From its name (any case) or number.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_uppercase().as_str() {
            "RSASHA256" | "8" => Some(Self::RsaSha256),
            "RSASHA512" | "10" => Some(Self::RsaSha512),
            "ECDSAP256SHA256" | "13" => Some(Self::EcdsaP256Sha256),
            "ECDSAP384SHA384" | "14" => Some(Self::EcdsaP384Sha384),
            _ => None,
        }
    }

    /// The key size to ask for, for RSA.
    #[must_use]
    pub fn rsa_bits(self) -> Option<u32> {
        matches!(self, Self::RsaSha256 | Self::RsaSha512).then_some(2048)
    }
}

/// A key to make, or to put on another server (with its private key).
#[derive(Debug, Clone)]
pub struct NewKey {
    /// What it signs.
    pub key_type: KeyType,
    /// Its algorithm.
    pub algorithm: Algorithm,
    /// Whether it signs at once.
    pub active: bool,
    /// The private key to use (as the server gave it out), instead of making a new one.
    pub private_key: Option<SecretString>,
}

/// A key a server has for a zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsKey {
    /// The server's own number for it.
    pub id: u64,
    /// What it signs.
    pub key_type: KeyType,
    /// Its algorithm.
    pub algorithm: Algorithm,
    /// Whether it signs.
    pub active: bool,
    /// Its key tag.
    pub key_tag: u16,
    /// The DNSKEY record's data (`257 3 13 <base64>`): the same key on every server.
    pub dnskey: String,
    /// Its DS records for the parent zone (none for a ZSK).
    pub ds: Vec<String>,
}

/// The key tag of a DNSKEY record's data (`flags protocol algorithm base64-key`), RFC 4034
/// appendix B. `None` when it cannot be read.
#[must_use]
pub fn key_tag(dnskey: &str) -> Option<u16> {
    let mut parts = dnskey.split_whitespace();
    let flags: u16 = parts.next()?.parse().ok()?;
    let protocol: u8 = parts.next()?.parse().ok()?;
    let algorithm: u8 = parts.next()?.parse().ok()?;
    let key = base64_decode(&parts.collect::<String>())?;
    let mut rdata = Vec::with_capacity(4 + key.len());
    rdata.extend_from_slice(&flags.to_be_bytes());
    rdata.push(protocol);
    rdata.push(algorithm);
    rdata.extend_from_slice(&key);
    let mut sum: u32 = 0;
    for (i, byte) in rdata.iter().enumerate() {
        sum += if i % 2 == 0 {
            u32::from(*byte) << 8
        } else {
            u32::from(*byte)
        };
    }
    sum += (sum >> 16) & 0xffff;
    u16::try_from(sum & 0xffff).ok()
}

/// The key tags in DS records' raw data (key tag, algorithm, digest type, digest), as a
/// resolver hands them over.
#[must_use]
pub fn ds_key_tags(raw: &[Vec<u8>]) -> Vec<u16> {
    raw.iter()
        .filter(|r| r.len() > 4)
        .map(|r| u16::from_be_bytes([r[0], r[1]]))
        .collect()
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(u32::from(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    };
    let bytes: Vec<u8> = text.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n: u32 = 0;
        for (i, c) in chunk.iter().enumerate() {
            n |= value(*c)? << (18 - 6 * i);
        }
        let [_, a, b, c] = n.to_be_bytes();
        out.push(a);
        if chunk.len() > 2 {
            out.push(b);
        }
        if chunk.len() > 3 {
            out.push(c);
        }
        if chunk.len() == 1 {
            return None;
        }
    }
    Some(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The root zone's KSK-2017 has the well-known key tag 20326.
    #[test]
    fn key_tags_match_known_keys() {
        let root_ksk = "257 3 8 AwEAAaz/tAm8yTn4Mfeh5eyI96WSVexTBAvkMgJzkKTOiW1vkIbzxeF3+/4RgWOq7HrxRixHlFlExOLAJr5emLvN7SWXgnLh4+B5xQlNVz8Og8kvArMtNROxVQuCaSnIDdD5LKyWbRd2n9WGe2R8PzgCmr3EgVLrjyBxWezF0jLHwVN8efS3rCj/EWgvIWgb9tarpVUDK/b58Da+sqqls3eNbuv7pr+eoZG+SrDK6nWeL3c6H5Apxz7LjVc1uTIdsIXxuOLYA4/ilBmSVIzuDWfdRUfhHdY6+cn8HFRm+2hM8AnXGXws9555KrUB5qihylGa8subX2Nn6UwNR1AkUTV74bU=";
        assert_eq!(key_tag(root_ksk), Some(20326));
        // flags 257, protocol 3, algorithm 13, no key: 0x0101 + 0x030d.
        assert_eq!(key_tag("257 3 13"), Some(0x0101 + 0x030d));
        assert_eq!(key_tag("not a key"), None);
    }

    #[test]
    fn names_and_numbers_of_algorithms() {
        assert_eq!(
            Algorithm::parse("ecdsap256sha256"),
            Some(Algorithm::EcdsaP256Sha256)
        );
        assert_eq!(Algorithm::parse("14").unwrap().as_str(), "ECDSAP384SHA384");
        assert_eq!(Algorithm::parse("RSASHA1"), None);
        assert_eq!(Algorithm::RsaSha512.rsa_bits(), Some(2048));
        assert_eq!(KeyType::parse("CSK"), Some(KeyType::Csk));
    }

    #[test]
    fn ds_key_tags_come_from_the_first_two_bytes() {
        assert_eq!(
            ds_key_tags(&[vec![0x4f, 0x66, 13, 2, 0xaa], vec![1, 2]]),
            [20326]
        );
    }
}
