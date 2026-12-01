//! Mailbox password hashes brought over from another panel.
//!
//! The mail server (Stalwart) takes a password hash in place of a password and checks logins
//! against it, for the crypt formats (`$1$`, `$5$`, `$6$`, `$2y$`, ...), `$argon2...` and the
//! LDAP-style ones (`{SHA}`, `{SSHA}`, `{SHA256}`, ...). So an imported mailbox keeps its
//! password, though nobody here ever learns it. Dovecot writes some crypt hashes with a scheme
//! in front (`{SHA512-CRYPT}$6$...`); the server does not read that form, so it is taken off.

/// Longest hash accepted.
pub const MAX_HASH_LEN: usize = 256;

const CRYPT: [&str; 7] = ["$1$", "$5$", "$6$", "$2a$", "$2b$", "$2y$", "$argon2"];
const LDAP: [&str; 6] = [
    "{SHA}",
    "{SSHA}",
    "{SHA256}",
    "{SSHA256}",
    "{SHA512}",
    "{SSHA512}",
];
const DOVECOT_CRYPT: [&str; 5] = [
    "{CRYPT}",
    "{MD5-CRYPT}",
    "{SHA256-CRYPT}",
    "{SHA512-CRYPT}",
    "{BLF-CRYPT}",
];

/// The hash in the form the mail server reads, or `None` when it is not a hash of a kind it
/// knows (or not a sane string).
#[must_use]
pub fn normalize_password_hash(hash: &str) -> Option<String> {
    let hash = hash.trim();
    if hash.is_empty() || hash.len() > MAX_HASH_LEN || !hash.chars().all(|c| c.is_ascii_graphic()) {
        return None;
    }
    let upper = hash.to_ascii_uppercase();
    let bare = DOVECOT_CRYPT
        .iter()
        .find(|p| upper.starts_with(*p))
        .map_or(hash, |p| &hash[p.len()..]);
    let long_enough = |prefix: &str| bare.len() > prefix.len() + 8;
    if CRYPT.iter().any(|p| bare.starts_with(p) && long_enough(p)) {
        return Some(bare.to_owned());
    }
    let upper = bare.to_ascii_uppercase();
    LDAP.iter()
        .find(|p| upper.starts_with(*p) && long_enough(p))
        .map(|p| format!("{p}{}", &bare[p.len()..]))
}

/// Whether a password given to the mail server is one of the hashes it reads.
#[must_use]
pub fn is_password_hash(secret: &str) -> bool {
    normalize_password_hash(secret).as_deref() == Some(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_hashes_are_kept_in_the_servers_form() {
        let sha512 = "$6$abcdefgh$ZvJb6lXqv1Yy1h1bP0zv2c3r0k1T7m3gFZb6K3iQ0u7G4x3m1aR8yU0n1c2d3e4f5g6h7i8j9k0l1m2n3o4p5q";
        assert_eq!(normalize_password_hash(sha512).as_deref(), Some(sha512));
        assert_eq!(
            normalize_password_hash(&format!("{{SHA512-CRYPT}}{sha512}")).as_deref(),
            Some(sha512)
        );
        assert_eq!(
            normalize_password_hash("{sha}W6ph5Mm5Pz8GgiULbPgzG37mj9g=").as_deref(),
            Some("{SHA}W6ph5Mm5Pz8GgiULbPgzG37mj9g=")
        );
        assert!(is_password_hash(sha512));
        assert!(is_password_hash("{SHA}W6ph5Mm5Pz8GgiULbPgzG37mj9g="));
    }

    #[test]
    fn other_strings_are_not_hashes() {
        for no in [
            "",
            "Plain-Pass-1234!",
            "$6$",
            "{SHA}",
            "{PLAIN}secret-secret",
            "$6$abc def$xyzxyzxyzxyz",
            &format!("$6${}", "a".repeat(300)),
        ] {
            assert_eq!(normalize_password_hash(no), None, "{no}");
            assert!(!is_password_hash(no), "{no}");
        }
    }
}
