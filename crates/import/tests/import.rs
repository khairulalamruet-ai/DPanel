//! Reading backups of other panels from archives built in memory.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::Write as _;

use builtpanel_import::{
    DomainKind, Engine, ImportError, Limits, SourceKind, parse_zone, read_backup,
};

fn tar_gz(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, content) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(content.len() as u64);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut h, path, content.as_bytes()).unwrap();
    }
    let raw = tar.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&raw).unwrap();
    gz.finish().unwrap()
}

const ZONE: &str = r#"$TTL 14400
@	14400	IN	SOA	ns1.old.example. hostmaster.example.com. (
		2024010101 ; serial
		3600 1800 1209600 86400 )
example.com.	14400	IN	NS	ns1.old.example.
example.com.	14400	IN	NS	ns2.old.example.
example.com.	14400	IN	A	203.0.113.10
www		14400	IN	CNAME	example.com.
mail		IN	A	203.0.113.11
example.com.	14400	IN	MX	10	mail.example.com.
example.com.	14400	IN	TXT	"v=spf1 +a +mx ip4:203.0.113.10 ~all"
_dmarc		IN	TXT	"v=DMARC1; p=none"
default._domainkey	IN	TXT	( "v=DKIM1; k=rsa; "
		"p=MIIBIjANBgkq" )
_sip._tcp	IN	SRV	10 5 5060 sip.example.com.
sub.example.com.	IN	A	203.0.113.12
"#;

fn cpmove() -> Vec<u8> {
    tar_gz(&[
        ("cpmove-alice/version", "pkgacct version 11.110\n"),
        (
            "cpmove-alice/cp/alice",
            "USER=alice\nDNS=example.com\nDNS1=parked.example.org\nCONTACTEMAIL=alice@example.net\nPLAN=gold\nSTARTDATE=1700000000\nLOCALE=en\n",
        ),
        (
            "cpmove-alice/userdata/main",
            "---\nmain_domain: example.com\naddon_domains:\n  shop.example.net: shop.example.com\nparked_domains:\n  - parked.example.org\nsub_domains:\n  - blog.example.com\n",
        ),
        (
            "cpmove-alice/userdata/example.com",
            "---\ndocumentroot: /home/alice/public_html\nhomedir: /home/alice\nphpversion: ea-php81\n",
        ),
        (
            "cpmove-alice/userdata/shop.example.net",
            "documentroot: /home/alice/shop\nphpversion: ea-php74\n",
        ),
        (
            "cpmove-alice/mysql/alice_wp.sql",
            "-- dump\nCREATE TABLE t (id int);\n",
        ),
        ("cpmove-alice/psql/alice_pg.sql", "-- pg dump\n"),
        (
            "cpmove-alice/mysql.sql",
            "GRANT USAGE ON *.* TO 'alice_wpu'@'localhost' IDENTIFIED BY PASSWORD '*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19';\nGRANT ALL PRIVILEGES ON `alice\\_wp`.* TO 'alice_wpu'@'localhost';\nGRANT SELECT, INSERT ON `alice\\_other`.* TO 'alice_wpu'@'localhost';\n",
        ),
        ("cpmove-alice/dnszones/example.com.db", ZONE),
        (
            "cpmove-alice/cron/alice",
            "MAILTO=alice@example.net\n# comment\n*/5 * * * * /usr/bin/php /home/alice/cron.php\n@daily /home/alice/backup.sh\n",
        ),
        (
            "cpmove-alice/homedir/etc/example.com/shadow",
            "info:$6$salt$hashhash:19000::::::\nsales:$6$salt2$hash2:19000::::::\n",
        ),
        (
            "cpmove-alice/homedir/etc/example.com/quota",
            "info:104857600\n",
        ),
        ("cpmove-alice/homedir/mail/example.com/info/cur/1", "mail"),
        (
            "cpmove-alice/homedir/public_html/index.php",
            "<?php echo 1;",
        ),
        ("cpmove-alice/homedir/public_html/a.txt", "abcd"),
        (
            "cpmove-alice/valiases/example.com",
            "support: bob@example.net, carol@example.org\n*: :fail: no such user\npiper: |/usr/bin/x\n",
        ),
        ("cpmove-alice/sslkeys/x.key", "key"),
    ])
}

#[test]
fn a_cpanel_backup_becomes_the_common_model() {
    let m = read_backup(cpmove().as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Cpanel);
    assert_eq!(m.source.version.as_deref(), Some("pkgacct version 11.110"));
    assert_eq!(m.account.username, "alice");
    assert_eq!(m.account.email.as_deref(), Some("alice@example.net"));
    assert_eq!(m.account.plan.as_deref(), Some("gold"));
    assert_eq!(m.account.created_at, Some(1_700_000_000));
    assert_eq!(m.account.main_domain.as_deref(), Some("example.com"));

    let d = |n: &str| {
        m.domains
            .iter()
            .find(|d| d.name == n)
            .unwrap_or_else(|| panic!("no {n}"))
    };
    assert_eq!(d("example.com").kind, DomainKind::Main);
    assert_eq!(d("example.com").docroot.as_deref(), Some("public_html"));
    assert_eq!(d("example.com").php_version.as_deref(), Some("8.1"));
    assert_eq!(d("shop.example.net").kind, DomainKind::Addon);
    assert_eq!(d("shop.example.net").docroot.as_deref(), Some("shop"));
    assert_eq!(d("shop.example.net").php_version.as_deref(), Some("7.4"));
    assert_eq!(d("blog.example.com").kind, DomainKind::Sub);
    assert_eq!(d("parked.example.org").kind, DomainKind::Alias);
    assert_eq!(m.domains.len(), 4, "{:?}", m.domains);

    assert_eq!(m.databases.len(), 2);
    let wp = m.databases.iter().find(|d| d.name == "alice_wp").unwrap();
    assert_eq!(wp.engine, Engine::Mysql);
    assert_eq!(wp.dump.as_ref().unwrap().as_str(), "mysql/alice_wp.sql");
    assert!(wp.dump_bytes.unwrap() > 0);
    assert_eq!(
        m.databases
            .iter()
            .find(|d| d.name == "alice_pg")
            .unwrap()
            .engine,
        Engine::Postgres
    );
    let user = &m.db_users[0];
    assert_eq!(user.name, "alice_wpu");
    assert_eq!(
        user.password_hash.as_deref(),
        Some("*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19")
    );
    assert_eq!(user.grants.len(), 2);
    assert_eq!(user.grants[0].database, "alice_wp");
    assert!(user.grants[0].all_privileges);
    assert_eq!(user.grants[1].database, "alice_other");
    assert_eq!(user.grants[1].privileges, ["SELECT", "INSERT"]);

    assert_eq!(m.cron_jobs.len(), 2);
    assert_eq!(m.cron_jobs[0].schedule, "*/5 * * * *");
    assert_eq!(m.cron_jobs[0].command, "/usr/bin/php /home/alice/cron.php");
    assert_eq!(m.cron_jobs[1].schedule, "@daily");

    assert_eq!(m.mailboxes.len(), 2);
    let info = m.mailboxes.iter().find(|b| b.local == "info").unwrap();
    assert_eq!(info.domain, "example.com");
    assert_eq!(info.quota_mb, Some(100));
    assert_eq!(info.password_hash.as_deref(), Some("$6$salt$hashhash"));
    assert_eq!(
        info.maildir.as_ref().unwrap().as_str(),
        "homedir/mail/example.com/info"
    );
    assert!(
        m.mailboxes
            .iter()
            .find(|b| b.local == "sales")
            .unwrap()
            .maildir
            .is_none()
    );
    assert_eq!(m.forwarders.len(), 1);
    assert_eq!(
        m.forwarders[0].destinations,
        ["bob@example.net", "carol@example.org"]
    );
    assert!(m.warnings.iter().any(|w| w.code == "forwarder_skipped"));

    let files = m.files.as_ref().unwrap();
    assert_eq!(files.root.as_str(), "homedir");
    assert_eq!(
        files.bytes,
        "<?php echo 1;".len() as u64
            + 4
            + 4
            + "info:$6$salt$hashhash:19000::::::\nsales:$6$salt2$hash2:19000::::::\n".len() as u64
            + "info:104857600\n".len() as u64
    );
    assert!(
        m.warnings
            .iter()
            .any(|w| w.code == "custom_certificate_skipped")
    );

    // Valid, and the JSON form round-trips.
    m.validate().unwrap();
    let json = serde_json::to_string(&m).unwrap();
    let back: builtpanel_import::ImportModel = serde_json::from_str(&json).unwrap();
    assert_eq!(back, m);
}

#[test]
fn the_zone_reader_handles_the_usual_zone_file() {
    let (z, skipped) = parse_zone("example.com", ZONE);
    assert!(skipped.is_empty(), "{skipped:?}");
    assert_eq!(z.name, "example.com");
    let find = |name: &str, t: &str| {
        z.records
            .iter()
            .filter(|r| r.name == name && r.rtype == t)
            .collect::<Vec<_>>()
    };
    // SOA and the apex name servers are not carried over.
    assert!(
        z.records
            .iter()
            .all(|r| r.rtype != "SOA" && !(r.rtype == "NS" && r.name == "@"))
    );
    assert_eq!(find("@", "A")[0].content, "203.0.113.10");
    assert_eq!(find("@", "A")[0].ttl, Some(14400));
    assert_eq!(find("www", "CNAME")[0].content, "example.com");
    assert_eq!(find("mail", "A")[0].ttl, Some(14400), "the $TTL default");
    assert_eq!(find("@", "MX")[0].priority, Some(10));
    assert_eq!(find("@", "MX")[0].content, "mail.example.com");
    assert_eq!(
        find("@", "TXT")[0].content,
        "v=spf1 +a +mx ip4:203.0.113.10 ~all"
    );
    assert_eq!(
        find("default._domainkey", "TXT")[0].content,
        "v=DKIM1; k=rsa; p=MIIBIjANBgkq"
    );
    let srv = &find("_sip._tcp", "SRV")[0];
    assert_eq!(
        (srv.priority, srv.content.as_str()),
        (Some(10), "5 5060 sip.example.com")
    );
    assert_eq!(find("sub", "A")[0].content, "203.0.113.12");
    // A type that is not carried over is named, not lost silently.
    let (_, skipped) = parse_zone("example.com", "@ IN HINFO a b\n@ IN A 192.0.2.1\n");
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0].contains("HINFO"));
}

#[test]
fn a_cyberpanel_backup_becomes_the_common_model() {
    let meta = r#"<?xml version="1.0" ?>
<VirtualHost>
  <metaVersion>2.0</metaVersion>
  <VERSION>2.3</VERSION>
  <domain>Example.com</domain>
  <phpSelection>PHP 8.1</phpSelection>
  <externalApp>examp1</externalApp>
  <adminEmail>owner@example.net</adminEmail>
  <ChildDomains>
    <domain><domain>blog.example.com</domain><phpSelection>PHP 7.4</phpSelection><path>/home/example.com/public_html/blog</path></domain>
  </ChildDomains>
  <Databases>
    <database><dbName>examp1_wp</dbName><dbUser>examp1_u</dbUser><password>*ABCDEF</password></database>
  </Databases>
  <Emails>
    <emailAccount><email>info@example.com</email><password>$6$x$y</password></emailAccount>
  </Emails>
</VirtualHost>"#;
    let archive = tar_gz(&[
        ("meta.xml", meta),
        ("examp1_wp.sql", "-- dump\n"),
        ("example.com/public_html/index.php", "x"),
    ]);
    let m = read_backup(archive.as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Cyberpanel);
    assert_eq!(m.account.username, "examp1");
    assert_eq!(m.account.main_domain.as_deref(), Some("example.com"));
    assert_eq!(m.domains[0].php_version.as_deref(), Some("8.1"));
    assert_eq!(m.domains[1].name, "blog.example.com");
    assert_eq!(m.domains[1].docroot.as_deref(), Some("public_html/blog"));
    assert_eq!(
        m.databases[0].dump.as_ref().unwrap().as_str(),
        "examp1_wp.sql"
    );
    assert_eq!(m.db_users[0].grants[0].database, "examp1_wp");
    assert_eq!(m.mailboxes[0].local, "info");
    assert_eq!(m.files.as_ref().unwrap().root.as_str(), "example.com");
    assert_eq!(m.files.as_ref().unwrap().entries, 1);
}

#[test]
fn hostile_or_foreign_archives_are_refused() {
    // Not a backup of a known panel.
    let other = tar_gz(&[("readme.txt", "hello")]);
    assert_eq!(
        read_backup(other.as_slice(), Limits::default()).unwrap_err(),
        ImportError::Unrecognised
    );
    // Not an archive at all.
    assert!(matches!(
        read_backup(
            &b"this is not a tar file at all, just text........"[..],
            Limits::default()
        ),
        Err(ImportError::Archive(_) | ImportError::Unrecognised)
    ));
    // A path that climbs out of the archive.
    let mut tar = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(1);
    h.set_entry_type(tar::EntryType::Regular);
    let name = b"cpmove-x/../../etc/passwd";
    h.as_old_mut().name[..name.len()].copy_from_slice(name);
    h.set_cksum();
    tar.append(&h, &b"x"[..]).unwrap();
    let raw = tar.into_inner().unwrap();
    assert!(matches!(
        read_backup(raw.as_slice(), Limits::default()),
        Err(ImportError::UnsafePath(_))
    ));
    // Too many entries.
    let many = tar_gz(&[("a/1", "x"), ("a/2", "x"), ("a/3", "x")]);
    let tight = Limits {
        max_entries: 2,
        ..Limits::default()
    };
    assert!(matches!(
        read_backup(many.as_slice(), tight),
        Err(ImportError::TooBig(_))
    ));
    // A model with a hostile name is not accepted.
    let evil = tar_gz(&[
        ("cpmove-x/cp/x", "USER=x\nDNS=bad_domain!.com\n"),
        ("cpmove-x/userdata/main", "main_domain: bad_domain!.com\n"),
        ("cpmove-x/mysql/a;DROP.sql", "x"),
    ]);
    let m = read_backup(evil.as_slice(), Limits::default()).unwrap();
    assert!(m.domains.is_empty() && m.databases.is_empty());
    assert!(m.warnings.iter().any(|w| w.code == "domain_skipped"));
    assert!(m.warnings.iter().any(|w| w.code == "database_skipped"));
}

#[test]
fn archive_paths_cannot_leave_the_archive() {
    for bad in [
        "",
        "/etc/passwd",
        "a/../b",
        "a//b",
        "./a",
        "a\\b",
        "..",
        "a/.",
    ] {
        assert!(builtpanel_import::ArchivePath::new(bad).is_err(), "{bad}");
    }
    assert!(builtpanel_import::ArchivePath::new("homedir/mail/x.com/info").is_ok());
    assert!(serde_json::from_str::<builtpanel_import::ArchivePath>("\"../x\"").is_err());
}

mod dry_run {
    use std::collections::BTreeSet;

    use builtpanel_import::{
        Action, Existing, Limits, OnConflict, Options, Resolution, plan, read_backup,
    };

    fn model() -> builtpanel_import::ImportModel {
        read_backup(super::cpmove().as_slice(), Limits::default()).unwrap()
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn on_an_empty_panel_everything_is_planned_in_order() {
        let p = plan(
            &model(),
            &Existing::default(),
            &Options {
                mail_supported: true,
                ..Options::default()
            },
        );
        assert!(p.ok, "{:?}", p.blockers);
        assert!(p.conflicts.is_empty());
        let actions: Vec<_> = p.steps.iter().map(|s| s.action.clone()).collect();
        assert_eq!(actions[0], Action::CreateAccount);
        assert!(actions.contains(&Action::RestoreFiles));
        assert_eq!(
            actions.iter().filter(|a| **a == Action::AddDomain).count(),
            4
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| **a == Action::CreateDatabase)
                .count(),
            1
        );
        assert_eq!(
            actions.iter().filter(|a| **a == Action::ImportDump).count(),
            1
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| **a == Action::CreateDbUser)
                .count(),
            1
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| **a == Action::CreateDnsZone)
                .count(),
            1
        );
        assert_eq!(
            actions.iter().filter(|a| **a == Action::AddCronJob).count(),
            2
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| **a == Action::CreateMailbox)
                .count(),
            2
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| **a == Action::CreateForwarder)
                .count(),
            1
        );
        // The account comes before what belongs to it; databases before their users.
        let pos = |a: Action| actions.iter().position(|x| *x == a).unwrap();
        assert!(pos(Action::CreateDatabase) < pos(Action::CreateDbUser));
        assert!(p.dump_bytes > 0 && p.file_bytes > 0);
        // Database names keep the (same) account prefix.
        assert!(p.model.databases.iter().any(|d| d.name == "alice_wp"));
        assert_eq!(p.model.account.username, "alice");
        // Without a mail service the mail is named as left out, not lost silently.
        let p = plan(&model(), &Existing::default(), &Options::default());
        assert!(p.ok);
        assert!(p.skipped.iter().any(|s| s.kind == "mail"));
        assert!(p.model.mailboxes.is_empty());
    }

    #[test]
    fn a_taken_account_name_stops_the_import_unless_it_may_be_renamed() {
        let existing = Existing {
            usernames: set(&["alice", "alice2"]),
            ..Existing::default()
        };
        let p = plan(&model(), &existing, &Options::default());
        assert!(!p.ok);
        assert_eq!(p.conflicts[0].kind, "username");
        assert_eq!(p.conflicts[0].resolution, Resolution::Blocks);
        let p = plan(
            &model(),
            &existing,
            &Options {
                on_conflict: OnConflict::Rename,
                ..Options::default()
            },
        );
        assert!(p.ok, "{:?}", p.blockers);
        assert_eq!(p.model.account.username, "alice3");
        // The databases follow the new account name.
        assert!(
            p.model.databases.iter().any(|d| d.name == "alice3_wp"),
            "{:?}",
            p.model.databases
        );
        assert!(p.model.db_users[0].name.starts_with("alice3_"));
        assert!(
            p.model.db_users[0]
                .grants
                .iter()
                .all(|g| g.database.starts_with("alice3_"))
        );
        let renamed = p
            .steps
            .iter()
            .find(|s| s.action == Action::CreateAccount)
            .unwrap();
        assert_eq!(renamed.renamed_from.as_deref(), Some("alice"));
        // The operator may also just choose a name.
        let p = plan(
            &model(),
            &existing,
            &Options {
                username: Some("Carol".into()),
                ..Options::default()
            },
        );
        assert!(p.ok);
        assert_eq!(p.model.account.username, "carol");
        // A name that cannot be an account name is a blocker, not a panic.
        let p = plan(
            &model(),
            &Existing::default(),
            &Options {
                username: Some("1".into()),
                ..Options::default()
            },
        );
        assert!(!p.ok);
    }

    #[test]
    fn a_domain_in_the_way_blocks_or_is_left_out_and_takes_its_dns_with_it() {
        let existing = Existing {
            domains: set(&["shop.example.net", "example.com"]),
            ..Existing::default()
        };
        // The main domain cannot be skipped: it is the account.
        let p = plan(
            &model(),
            &existing,
            &Options {
                on_conflict: OnConflict::Skip,
                ..Options::default()
            },
        );
        assert!(!p.ok);
        assert!(p.blockers.iter().any(|b| b.contains("example.com")));
        // Renaming does not help with a domain.
        let p = plan(
            &model(),
            &existing,
            &Options {
                on_conflict: OnConflict::Rename,
                ..Options::default()
            },
        );
        assert!(!p.ok);
        // Another main domain, and the addon is skipped: the rest goes on.
        let p = plan(
            &model(),
            &Existing {
                domains: set(&["shop.example.net"]),
                ..Existing::default()
            },
            &Options {
                on_conflict: OnConflict::Skip,
                main_domain: Some("new.example.org".into()),
                ..Options::default()
            },
        );
        assert!(p.ok, "{:?}", p.blockers);
        assert!(p.skipped.iter().any(|s| s.name == "shop.example.net"));
        assert!(p.model.domains.iter().all(|d| d.name != "shop.example.net"));
        assert!(p.model.domains.iter().any(|d| d.name == "new.example.org"));
        // The zone of example.com is not carried (that domain is no longer there).
        assert!(p.model.dns_zones.is_empty());
        assert!(p.skipped.iter().any(|s| s.kind == "dns_zone"));
    }

    #[test]
    fn a_database_name_in_use_is_settled_by_the_policy() {
        let existing = Existing {
            db_names: set(&["alice_wp", "alice_wpu"]),
            ..Existing::default()
        };
        let p = plan(&model(), &existing, &Options::default());
        assert!(!p.ok);
        assert!(
            p.conflicts
                .iter()
                .any(|c| c.kind == "database" && c.resolution == Resolution::Blocks)
        );
        let p = plan(
            &model(),
            &existing,
            &Options {
                on_conflict: OnConflict::Rename,
                ..Options::default()
            },
        );
        assert!(p.ok);
        let db = p
            .model
            .databases
            .iter()
            .find(|d| {
                d.dump
                    .as_ref()
                    .is_some_and(|x| x.as_str() == "mysql/alice_wp.sql")
            })
            .unwrap();
        assert_eq!(db.name, "alice_wp2");
        // The user's grant follows the database's new name.
        assert!(
            p.model.db_users[0]
                .grants
                .iter()
                .any(|g| g.database == "alice_wp2")
        );
        let p = plan(
            &model(),
            &existing,
            &Options {
                on_conflict: OnConflict::Skip,
                ..Options::default()
            },
        );
        assert!(p.ok);
        assert!(p.model.databases.iter().all(|d| d.name != "alice_wp"));
        // The user was skipped as well, so nothing refers to the missing database.
        assert!(p.model.db_users.is_empty());
    }

    #[test]
    fn what_is_not_wanted_is_not_planned() {
        let p = plan(
            &model(),
            &Existing::default(),
            &Options {
                include: builtpanel_import::Include {
                    files: false,
                    databases: false,
                    dns: false,
                    cron: false,
                    mail: false,
                },
                ..Options::default()
            },
        );
        assert!(p.ok);
        let actions: Vec<_> = p.steps.iter().map(|s| s.action.clone()).collect();
        assert!(
            actions
                .iter()
                .all(|a| matches!(a, Action::CreateAccount | Action::AddDomain))
        );
        assert!(
            p.model.files.is_none() && p.model.databases.is_empty() && p.model.cron_jobs.is_empty()
        );
    }
}

#[test]
fn a_file_and_a_folder_can_be_taken_out_of_the_archive() {
    let archive = cpmove();
    let mut dump = Vec::new();
    let n = builtpanel_import::copy_file(&archive[..], "mysql/alice_wp.sql", &mut dump).unwrap();
    assert_eq!(dump, b"-- dump\nCREATE TABLE t (id int);\n");
    assert_eq!(n, dump.len() as u64);
    assert!(builtpanel_import::copy_file(&archive[..], "mysql/none.sql", &mut Vec::new()).is_err());

    // The files under public_html, packed again without that folder.
    let mut packed = Vec::new();
    let done = builtpanel_import::repack(
        &archive[..],
        |p| p.strip_prefix("homedir/public_html/").map(str::to_owned),
        &mut packed,
    )
    .unwrap();
    assert_eq!(done.entries, 2, "{done:?}");
    assert_eq!(done.bytes, 17);
    let mut names: Vec<String> = tar::Archive::new(flate2::read::GzDecoder::new(&packed[..]))
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["a.txt", "index.php"]);
}

#[test]
fn repacking_refuses_a_mapping_that_leaves_the_folder() {
    let archive = cpmove();
    let result = builtpanel_import::repack(
        &archive[..],
        |p| {
            p.strip_prefix("homedir/public_html/")
                .map(|r| format!("../{r}"))
        },
        Vec::new(),
    );
    assert!(result.is_err());
}

/// What the panel's export script makes on a Webuzo server (the layout, with made-up data).
fn webuzo_export() -> Vec<u8> {
    tar_gz(&[
        (
            "webuzo/info",
            r#"{"domain":"example.com","user":"alice","email":"alice@example.org","plan":"Gold","homedir":"/home/alice","created":1700000000,"domains":{"example.com":{"path":"/home/alice/public_html","force_https":1},"blog.example.net":{"path":"/home/alice/blog","force_https":0}}}"#,
        ),
        (
            "webuzo/domains.json",
            r#"[{"domain":"example.com","type":"primary","path":"/home/alice/public_html","php_version":"php82"},
                {"domain":"shop.example.com","type":"subdomain","path":"/home/alice/shop","php_version":""},
                {"domain":"example.org","type":"parked","path":"/home/alice/public_html","php_version":null}]"#,
        ),
        (
            "webuzo/emails.json",
            r#"[{"emailuser":"info","domain":"example.com","password":"abcdef","quota_limit":"536870912"},
                {"emailuser":"bad/name","domain":"example.com","password":"x","quota_limit":0}]"#,
        ),
        (
            "webuzo/pgsql",
            r#"{"dbs":{"alice_pg":"alice_pg"},"dbusers":{"alice_pgu":"alice_pgu"},"grant":{"alice_pg":{"alice_pgu":"ALL"}}}"#,
        ),
        ("mysql/alice_wp.sql", "-- dump\nCREATE TABLE t (id int);\n"),
        ("psql/alice_pg.sql", "-- pg dump\n"),
        (
            "mysql.sql",
            "GRANT USAGE ON *.* TO `alice_wpu`@`localhost` IDENTIFIED BY PASSWORD '*0123456789ABCDEF0123456789ABCDEF01234567';\nGRANT ALL PRIVILEGES ON `alice_wp`.* TO `alice_wpu`@`localhost`;\n",
        ),
        ("dnszones/example.com.db", ZONE),
        (
            "cron/alice",
            "MAILTO=\"\"\n*/5 * * * * php /home/alice/public_html/cron.php\n",
        ),
        ("homedir/public_html/index.php", "<?php echo 1;"),
        ("homedir/blog/index.html", "blog"),
        ("homedir/mail/example.com/info/cur/1", "mail"),
    ])
}

#[test]
fn a_webuzo_export_becomes_the_common_model() {
    let m = read_backup(webuzo_export().as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Webuzo);
    assert_eq!(m.account.username, "alice");
    assert_eq!(m.account.email.as_deref(), Some("alice@example.org"));
    assert_eq!(m.account.plan.as_deref(), Some("Gold"));
    assert_eq!(m.account.main_domain.as_deref(), Some("example.com"));
    assert_eq!(m.account.created_at, Some(1_700_000_000));

    let d = |n: &str| m.domains.iter().find(|d| d.name == n).unwrap();
    assert_eq!(
        m.domains[0].name, "example.com",
        "the main domain comes first"
    );
    assert_eq!(d("example.com").kind, DomainKind::Main);
    assert_eq!(d("example.com").docroot.as_deref(), Some("public_html"));
    assert_eq!(d("example.com").php_version.as_deref(), Some("8.2"));
    assert_eq!(d("shop.example.com").kind, DomainKind::Sub);
    assert_eq!(d("shop.example.com").docroot.as_deref(), Some("shop"));
    assert_eq!(d("example.org").kind, DomainKind::Alias);
    assert_eq!(
        d("blog.example.net").kind,
        DomainKind::Addon,
        "from the account's own list"
    );
    assert_eq!(d("blog.example.net").docroot.as_deref(), Some("blog"));

    let db = |n: &str| m.databases.iter().find(|d| d.name == n).unwrap();
    assert_eq!(db("alice_wp").engine, Engine::Mysql);
    assert!(db("alice_wp").dump.is_some());
    assert_eq!(db("alice_pg").engine, Engine::Postgres);
    let wpu = m.db_users.iter().find(|u| u.name == "alice_wpu").unwrap();
    assert_eq!(
        wpu.password_hash.as_deref(),
        Some("*0123456789ABCDEF0123456789ABCDEF01234567"),
        "MariaDB writes names in backticks"
    );
    assert!(
        wpu.grants
            .iter()
            .any(|g| g.database == "alice_wp" && g.all_privileges)
    );
    let pgu = m.db_users.iter().find(|u| u.name == "alice_pgu").unwrap();
    assert_eq!(pgu.engine, Engine::Postgres);
    assert_eq!(pgu.grants[0].database, "alice_pg");

    assert_eq!(m.dns_zones.len(), 1);
    assert_eq!(m.cron_jobs.len(), 1);
    assert_eq!(m.cron_jobs[0].schedule, "*/5 * * * *");

    assert_eq!(m.mailboxes.len(), 1, "a name with a slash is left out");
    let mb = &m.mailboxes[0];
    assert_eq!(
        (mb.local.as_str(), mb.domain.as_str()),
        ("info", "example.com")
    );
    assert_eq!(mb.quota_mb, Some(512));
    assert_eq!(mb.password_hash.as_deref(), Some("{SHA}abcdef"));
    assert!(mb.maildir.is_some());

    let files = m.files.as_ref().unwrap();
    assert_eq!(files.root.as_str(), "homedir");
    assert!(files.entries >= 3);
}

#[test]
fn a_webuzo_export_without_its_info_is_refused() {
    let bad = tar_gz(&[("webuzo/info", "not json"), ("mysql.sql", "")]);
    assert!(matches!(
        read_backup(bad.as_slice(), Limits::default()),
        Err(ImportError::Invalid(_))
    ));
}

/// What the panel's export script makes on a CWP server (the rows as `mysql -N -B` writes them).
fn cwp_export() -> Vec<u8> {
    tar_gz(&[
        (
            "cwp/user.tsv",
            "alice\texample.com\ta@example.org\tGold Plan\t1700000000\t/home/alice\n",
        ),
        ("cwp/domains.tsv", "shop.example.net\t/home/alice/shop\n"),
        (
            "cwp/subdomains.tsv",
            "blog\texample.com\t/home/alice/public_html/blog\n",
        ),
        (
            "cwp/emails.tsv",
            "info@example.com\t$1$abcdefgh$S6RVAHRlXVzQ2O4G8xn1H/\t536870912\texample.com\n",
        ),
        (
            "cwp/forwarders.tsv",
            "sales@example.com\tinfo@example.com,boss@gmail.com\n@shop.example.net\tinfo@example.com\n",
        ),
        ("mysql/alice_wp.sql", "CREATE TABLE t (id int);\n"),
        (
            "mysql.sql",
            "GRANT ALL PRIVILEGES ON `alice_wp`.* TO `alice_wpu`@`localhost`;\n",
        ),
        ("dnszones/example.com.db", ZONE),
        (
            "cron/alice",
            "*/5 * * * * php /home/alice/public_html/cron.php\n",
        ),
        ("homedir/public_html/index.php", "<?php echo 1;"),
        ("homedir/shop/index.html", "shop"),
        (
            "homedir/mail/example.com/info/cur/1700000000.M1:2,S",
            "Subject: hi\n",
        ),
    ])
}

#[test]
fn a_cwp_export_becomes_the_common_model() {
    let m = read_backup(cwp_export().as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Cwp);
    assert_eq!(m.account.username, "alice");
    assert_eq!(m.account.plan.as_deref(), Some("Gold Plan"));
    assert_eq!(m.account.created_at, Some(1_700_000_000));
    let d = |n: &str| m.domains.iter().find(|d| d.name == n).unwrap();
    assert_eq!(m.domains[0].name, "example.com");
    assert_eq!(d("example.com").kind, DomainKind::Main);
    assert_eq!(d("shop.example.net").kind, DomainKind::Addon);
    assert_eq!(d("shop.example.net").docroot.as_deref(), Some("shop"));
    assert_eq!(d("blog.example.com").kind, DomainKind::Sub);
    assert_eq!(
        d("blog.example.com").docroot.as_deref(),
        Some("public_html/blog")
    );
    assert!(
        m.databases
            .iter()
            .any(|db| db.name == "alice_wp" && db.dump.is_some())
    );
    assert!(m.db_users.iter().any(|u| u.name == "alice_wpu"));
    assert_eq!(m.dns_zones.len(), 1);
    assert_eq!(m.cron_jobs.len(), 1);
    assert_eq!(m.mailboxes.len(), 1);
    let b = &m.mailboxes[0];
    assert_eq!(
        (b.local.as_str(), b.domain.as_str()),
        ("info", "example.com")
    );
    assert_eq!(b.quota_mb, Some(512));
    assert_eq!(
        b.password_hash.as_deref(),
        Some("$1$abcdefgh$S6RVAHRlXVzQ2O4G8xn1H/")
    );
    assert!(b.maildir.is_some());
    let f = |l: &str| m.forwarders.iter().find(|f| f.local == l).unwrap();
    assert_eq!(
        f("sales").destinations,
        vec!["info@example.com", "boss@gmail.com"]
    );
    assert_eq!(f("*").domain, "shop.example.net", "a catch-all");
    assert!(m.files.is_some());
}

/// What the panel's export script makes on a DirectAdmin server.
fn directadmin_export() -> Vec<u8> {
    tar_gz(&[
        (
            "directadmin/user.conf",
            "username=alice\ndomain=example.com\nemail=a@example.org\npackage=Gold\ndate_created=Tue Jan 30 12:00:00 2024\n",
        ),
        ("directadmin/home", "/home/alice\n"),
        ("directadmin/domains.list", "example.com\nshop.net\n"),
        ("directadmin/domains/example.com.subdomains", "blog\n"),
        (
            "directadmin/domains/example.com.pointers",
            "example.org=type=alias\n",
        ),
        (
            "directadmin/mail/example.com/passwd",
            "info:$6$abcdefgh$xyz:5001:12::/home/alice/imap/example.com/info:/bin/false\n",
        ),
        ("directadmin/mail/example.com/quota", "info:536870912\n"),
        (
            "directadmin/mail/example.com/aliases",
            "sales: info@example.com,boss@gmail.com\nbad: |/usr/bin/script\n",
        ),
        ("mysql/alice_wp.sql", "CREATE TABLE t (id int);\n"),
        (
            "mysql.sql",
            "GRANT ALL PRIVILEGES ON `alice_wp`.* TO `alice_wpu`@`localhost`;\n",
        ),
        ("dnszones/example.com.db", ZONE),
        ("cron/alice", "*/5 * * * * php cron.php\n"),
        ("homedir/public_html/index.php", "<?php echo 1;"),
        ("homedir/domains/shop.net/public_html/index.html", "shop"),
        (
            "homedir/mail/example.com/info/cur/1700000000.M1:2,S",
            "Subject: hi\n",
        ),
    ])
}

#[test]
fn a_directadmin_export_becomes_the_common_model() {
    let m = read_backup(directadmin_export().as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Directadmin);
    assert_eq!(m.account.username, "alice");
    assert_eq!(m.account.plan.as_deref(), Some("Gold"));
    let d = |n: &str| m.domains.iter().find(|d| d.name == n).unwrap();
    assert_eq!(m.domains[0].name, "example.com");
    assert_eq!(d("example.com").docroot.as_deref(), Some("public_html"));
    assert_eq!(d("shop.net").kind, DomainKind::Addon);
    assert_eq!(
        d("shop.net").docroot.as_deref(),
        Some("domains/shop.net/public_html")
    );
    assert_eq!(d("blog.example.com").kind, DomainKind::Sub);
    assert_eq!(
        d("blog.example.com").docroot.as_deref(),
        Some("public_html/blog")
    );
    assert_eq!(d("example.org").kind, DomainKind::Alias);
    assert!(
        m.databases
            .iter()
            .any(|db| db.name == "alice_wp" && db.dump.is_some())
    );
    assert_eq!(m.dns_zones.len(), 1);
    assert_eq!(m.cron_jobs.len(), 1);
    assert_eq!(m.mailboxes.len(), 1);
    let b = &m.mailboxes[0];
    assert_eq!(b.password_hash.as_deref(), Some("$6$abcdefgh$xyz"));
    assert_eq!(b.quota_mb, Some(512));
    assert!(b.maildir.is_some());
    assert_eq!(m.forwarders.len(), 1);
    assert_eq!(
        m.forwarders[0].destinations,
        vec!["info@example.com", "boss@gmail.com"]
    );
    assert!(m.warnings.iter().any(|w| w.code == "forwarder_skipped"));
}

/// A backup DirectAdmin made itself, compressed with zstd as DirectAdmin does now.
fn directadmin_backup() -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let files: &[(&str, &str)] = &[
        (
            "backup/user.conf",
            "username=alice\ndomain=Example.com\nemail=a@example.org\npackage=Gold\n",
        ),
        (
            "backup/crontab.conf",
            "MAILTO=a@example.org\n1=*/5 * * * * php cron.php\n",
        ),
        ("backup/example.com/domain.conf", "domain=example.com\n"),
        ("backup/example.com/subdomain.list", "blog\n"),
        (
            "backup/example.com/domain.pointers",
            "example.org=type=alias\n",
        ),
        ("backup/example.com/email/passwd", "info:$6$abcdefgh$xyz\n"),
        ("backup/example.com/email/quota", "info:536870912\n"),
        (
            "backup/example.com/email/aliases",
            "sales: boss@gmail.com\n",
        ),
        ("backup/example.com/example.com.db", ZONE),
        ("backup/shop.net/domain.conf", "domain=shop.net\n"),
        ("backup/alice_wp.sql", "CREATE TABLE t (id int);\n"),
        (
            "backup/alice_wp.conf",
            "accesshosts=0=localhost\nalice_wpu=alter_priv=Y&passwd=%2A2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19\n",
        ),
        (
            "backup/alice_old.conf",
            "alice_old=passwd=%2A2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19\n",
        ),
        ("backup/home.tar.gz", "not read"),
        ("domains/example.com/public_html/index.php", "<?php echo 1;"),
        ("domains/example.com/logs/access.log", "skipped"),
        ("domains/shop.net/public_html/index.html", "shop"),
        (
            "imap/example.com/info/Maildir/cur/1700000000.M1:2,S",
            "Subject: hi\n",
        ),
    ];
    for (path, content) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(content.len() as u64);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut h, path, content.as_bytes()).unwrap();
    }
    zstd::stream::encode_all(tar.into_inner().unwrap().as_slice(), 3).unwrap()
}

#[test]
fn a_directadmin_backup_is_converted_then_read() {
    use builtpanel_import::directadmin;
    let raw = directadmin_backup();
    assert!(directadmin::is_backup(raw.as_slice()));
    assert!(!directadmin::is_backup(directadmin_export().as_slice()));
    let mut out = Vec::new();
    let done = directadmin::convert_backup(|| Ok(raw.as_slice()), &mut out).unwrap();
    assert_eq!(done.user, "alice");
    assert_eq!(done.main_domain.as_deref(), Some("example.com"));
    assert!(done.databases.contains("alice_wp"));
    assert_eq!(
        done.mailboxes.iter().collect::<Vec<_>>(),
        vec!["info@example.com"]
    );
    let m = read_backup(out.as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Directadmin);
    let d = |n: &str| m.domains.iter().find(|d| d.name == n).unwrap();
    assert_eq!(d("example.com").docroot.as_deref(), Some("public_html"));
    assert_eq!(
        d("shop.net").docroot.as_deref(),
        Some("domains/shop.net/public_html")
    );
    assert_eq!(d("blog.example.com").kind, DomainKind::Sub);
    assert_eq!(d("example.org").kind, DomainKind::Alias);
    assert_eq!(m.dns_zones.len(), 1);
    assert_eq!(m.cron_jobs.len(), 1);
    assert!(m.databases.iter().any(|db| db.name == "alice_wp"));
    let u = m.db_users.iter().find(|u| u.name == "alice_wpu").unwrap();
    assert_eq!(
        u.password_hash.as_deref(),
        Some("*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19")
    );
    let b = &m.mailboxes[0];
    assert_eq!((b.local.as_str(), b.quota_mb), ("info", Some(512)));
    assert!(b.maildir.is_some());
    assert_eq!(m.forwarders.len(), 1);
    assert!(m.warnings.iter().any(|w| w.code == "backup_part_skipped"));
    assert!(
        m.warnings.iter().any(|w| w
            .message
            .contains("`alice_old` has its users in the backup but no data")),
        "{:?}",
        m.warnings
    );
    // The files: the main domain's web root as `public_html`, the logs left behind.
    let mut names = Vec::new();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(out.as_slice()));
    for e in tar.entries().unwrap() {
        names.push(e.unwrap().path().unwrap().to_string_lossy().into_owned());
    }
    assert!(names.contains(&"homedir/public_html/index.php".to_owned()));
    assert!(names.contains(&"homedir/domains/shop.net/public_html/index.html".to_owned()));
    assert!(names.contains(&"homedir/mail/example.com/info/cur/1700000000.M1:2,S".to_owned()));
    assert!(
        !names
            .iter()
            .any(|n| n.contains("access.log") || n.contains("home.tar"))
    );
}

/// What the panel's export script makes on a VestaCP server.
fn vestacp_export() -> Vec<u8> {
    tar_gz(&[
        ("vesta/user", "alice\n"),
        ("vesta/home", "/home/alice\n"),
        (
            "vesta/user.conf",
            "FNAME='Alice'\nPACKAGE='gold'\nCONTACT='alice@example.org'\nDATE='2024-01-30'\n",
        ),
        (
            "vesta/web.conf",
            "DOMAIN='example.com' IP='203.0.113.10' ALIAS='www.example.com,example.org' TPL='default' SUSPENDED='no'\nDOMAIN='blog.example.com' IP='203.0.113.10' ALIAS='www.blog.example.com' SUSPENDED='no'\nDOMAIN='shop.net' IP='203.0.113.10' ALIAS='' SUSPENDED='no'\n",
        ),
        (
            "vesta/mail.conf",
            "DOMAIN='example.com' ANTIVIRUS='yes' CATCHALL='boss@gmail.com' ACCOUNTS='2'\nDOMAIN='mailonly.org' ACCOUNTS='0'\n",
        ),
        (
            "vesta/dns.conf",
            "DOMAIN='example.com' IP='203.0.113.10' TPL='default'\n",
        ),
        (
            "vesta/mail/example.com.conf",
            "ACCOUNT='info' ALIAS='sales,hello' AUTOREPLY='no' FWD='' FWD_ONLY='' MD5='{MD5}$1$abcdefgh$0123456789abcdefghijkl' QUOTA='512' U_DISK='1'\nACCOUNT='ops' ALIAS='' AUTOREPLY='no' FWD='team@gmail.com' FWD_ONLY='yes' MD5='{MD5}$1$hgfedcba$0123456789abcdefghijkl' QUOTA='unlimited'\n",
        ),
        (
            "vesta/db.conf",
            "DB='alice_wp' DBUSER='alice_wpu' MD5='*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19' HOST='localhost' TYPE='mysql' CHARSET='UTF8'\n",
        ),
        ("mysql/alice_wp.sql", "CREATE TABLE t (id int);\n"),
        ("mysql.sql", ""),
        ("dnszones/example.com.db", ZONE),
        (
            "cron/alice",
            "MAILTO=alice@example.org\n*/5 * * * * php cron.php\n",
        ),
        ("homedir/public_html/index.php", "<?php echo 1;"),
        ("homedir/web/shop.net/public_html/index.html", "shop"),
        (
            "homedir/mail/example.com/info/cur/1700000000.M1:2,S",
            "Subject: hi\n",
        ),
    ])
}

#[test]
fn a_vestacp_export_becomes_the_common_model() {
    let m = read_backup(vestacp_export().as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Vestacp);
    assert_eq!(m.account.username, "alice");
    assert_eq!(m.account.plan.as_deref(), Some("gold"));
    assert_eq!(m.account.email.as_deref(), Some("alice@example.org"));
    let d = |n: &str| m.domains.iter().find(|d| d.name == n).unwrap();
    assert_eq!(m.domains[0].name, "example.com");
    assert_eq!(d("example.com").docroot.as_deref(), Some("public_html"));
    assert_eq!(d("blog.example.com").kind, DomainKind::Sub);
    assert_eq!(
        d("blog.example.com").docroot.as_deref(),
        Some("web/blog.example.com/public_html")
    );
    assert_eq!(d("shop.net").kind, DomainKind::Addon);
    assert_eq!(d("example.org").kind, DomainKind::Alias);
    assert_eq!(d("mailonly.org").kind, DomainKind::Addon);
    assert!(!m.domains.iter().any(|d| d.name.starts_with("www.")));
    assert!(
        m.databases
            .iter()
            .any(|db| db.name == "alice_wp" && db.engine == Engine::Mysql)
    );
    let u = m.db_users.iter().find(|u| u.name == "alice_wpu").unwrap();
    assert_eq!(
        u.password_hash.as_deref(),
        Some("*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19")
    );
    assert_eq!(u.grants[0].database, "alice_wp");
    assert_eq!(m.dns_zones.len(), 1);
    assert_eq!(m.cron_jobs.len(), 1);
    assert_eq!(m.mailboxes.len(), 2);
    let info = m.mailboxes.iter().find(|b| b.local == "info").unwrap();
    assert_eq!(
        info.password_hash.as_deref(),
        Some("$1$abcdefgh$0123456789abcdefghijkl")
    );
    assert_eq!(info.quota_mb, Some(512));
    assert!(info.maildir.is_some());
    let ops = m.mailboxes.iter().find(|b| b.local == "ops").unwrap();
    assert_eq!(ops.quota_mb, None);
    assert!(ops.maildir.is_none());
    let fwd = |l: &str| m.forwarders.iter().find(|f| f.local == l).unwrap();
    assert_eq!(fwd("sales").destinations, vec!["info@example.com"]);
    assert_eq!(fwd("ops").destinations, vec!["team@gmail.com"]);
    assert_eq!(fwd("*").destinations, vec!["boss@gmail.com"]);
}

/// What the panel's export script makes on a Plesk server.
fn plesk_export() -> Vec<u8> {
    tar_gz(&[
        ("plesk/user", "alice-web\n"),
        ("plesk/home", "/var/www/vhosts/example.com\n"),
        (
            "plesk/account.tsv",
            "alice-web\texample.com\talice@example.org\tDefault Domain\t1706572800\n",
        ),
        (
            "plesk/domains.tsv",
            "3\texample.com\t0\t/var/www/vhosts/example.com/httpdocs\tvrt_hst\n\
             4\tblog.example.com\t3\t/var/www/vhosts/example.com/blog.example.com\tvrt_hst\n\
             5\tshop.net\t0\t/var/www/vhosts/example.com/httpdocs/shop\tvrt_hst\n\
             6\tgo.example.net\t0\t\tstd_fwd\n",
        ),
        ("plesk/aliases.tsv", "example.org\texample.com\n"),
        (
            "plesk/mail.tsv",
            "info\texample.com\t536870912\ttrue\t$6$saltsalt$hash\n\
             ops\texample.com\t-1\ttrue\t\n\
             sales\texample.com\t-1\tfalse\t\n",
        ),
        (
            "plesk/forwarders.tsv",
            "ops\texample.com\tteam@gmail.com\n\
             sales\texample.com\tinfo@example.com\n\
             sales\texample.com\tboss@gmail.com\n\
             hello\texample.com\tinfo@example.com\n",
        ),
        (
            "plesk/db_users.tsv",
            "wpuser\twp_main\tmysql\npguser\tpg_app\tpostgresql\n",
        ),
        ("mysql/wp_main.sql", "CREATE TABLE t (id int);\n"),
        ("psql/pg_app.sql", "CREATE TABLE t (id int);\n"),
        (
            "mysql.sql",
            "GRANT USAGE ON *.* TO `wpuser`@`localhost` IDENTIFIED BY PASSWORD '*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19';\n\
             GRANT ALL PRIVILEGES ON `wp_main`.* TO `wpuser`@`localhost`;\n",
        ),
        ("dnszones/example.com.db", ZONE),
        ("cron/alice-web", "*/5 * * * * php httpdocs/cron.php\n"),
        ("homedir/public_html/index.php", "<?php echo 1;"),
        ("homedir/blog.example.com/index.html", "blog"),
        (
            "homedir/mail/example.com/info/cur/1700000000.M1:2,S",
            "Subject: hi\n",
        ),
    ])
}

#[test]
fn a_plesk_export_becomes_the_common_model() {
    let m = read_backup(plesk_export().as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Plesk);
    assert_eq!(m.account.username, "alice-web");
    assert_eq!(m.account.plan.as_deref(), Some("Default Domain"));
    assert_eq!(m.account.email.as_deref(), Some("alice@example.org"));
    assert_eq!(m.account.created_at, Some(1_706_572_800));
    let d = |n: &str| m.domains.iter().find(|d| d.name == n).unwrap();
    assert_eq!(m.domains[0].name, "example.com");
    assert_eq!(d("example.com").kind, DomainKind::Main);
    assert_eq!(d("example.com").docroot.as_deref(), Some("public_html"));
    assert_eq!(d("blog.example.com").kind, DomainKind::Sub);
    assert_eq!(
        d("blog.example.com").docroot.as_deref(),
        Some("blog.example.com")
    );
    assert_eq!(d("shop.net").kind, DomainKind::Addon);
    assert_eq!(d("shop.net").docroot.as_deref(), Some("public_html/shop"));
    assert_eq!(d("go.example.net").docroot, None);
    assert_eq!(d("example.org").kind, DomainKind::Alias);
    assert!(m.warnings.iter().any(|w| w.code == "domain_forwarding"));
    assert_eq!(m.databases.len(), 2);
    let wp = m.db_users.iter().find(|u| u.name == "wpuser").unwrap();
    assert_eq!(
        wp.password_hash.as_deref(),
        Some("*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19")
    );
    assert_eq!(wp.grants.len(), 1);
    let pg = m.db_users.iter().find(|u| u.name == "pguser").unwrap();
    assert_eq!(pg.engine, Engine::Postgres);
    assert_eq!(pg.grants[0].database, "pg_app");
    assert_eq!(m.dns_zones.len(), 1);
    assert_eq!(m.cron_jobs.len(), 1);
    assert_eq!(m.mailboxes.len(), 2);
    let info = m.mailboxes.iter().find(|b| b.local == "info").unwrap();
    assert_eq!(info.password_hash.as_deref(), Some("$6$saltsalt$hash"));
    assert_eq!(info.quota_mb, Some(512));
    assert!(info.maildir.is_some());
    let ops = m.mailboxes.iter().find(|b| b.local == "ops").unwrap();
    assert_eq!((ops.quota_mb, ops.password_hash.as_deref()), (None, None));
    assert!(m.warnings.iter().any(|w| w.code == "mail_password_missing"));
    assert!(m.warnings.iter().any(|w| w.code == "forward_copy"));
    let fwd = |l: &str| m.forwarders.iter().find(|f| f.local == l).unwrap();
    assert_eq!(
        fwd("sales").destinations,
        vec!["info@example.com", "boss@gmail.com"]
    );
    assert_eq!(fwd("hello").destinations, vec!["info@example.com"]);
    assert_eq!(fwd("ops").destinations, vec!["team@gmail.com"]);
}

/// What the panel's export script makes on an ISPConfig server.
fn ispconfig_export() -> Vec<u8> {
    tar_gz(&[
        ("ispconfig/user", "shopco\n"),
        ("ispconfig/home", "/var/www/clients/client1\n"),
        ("ispconfig/account.tsv", "shopco\towner@shop.test\tGold\n"),
        (
            "ispconfig/web_domains.tsv",
            "1\texample.com\tvhost\t0\t/var/www/clients/client1/web1\tweb\n\
             2\tblog.example.com\tvhostsubdomain\t1\t/var/www/clients/client1/web1\tblog\n\
             3\tshop.net\tvhost\t0\t/var/www/clients/client1/web2\tweb\n\
             4\texample.org\talias\t1\t\t\n\
             5\twww2.example.com\tsubdomain\t1\t\t\n",
        ),
        ("ispconfig/mail_domains.tsv", "example.com\nmailonly.org\n"),
        (
            "ispconfig/mail_users.tsv",
            "info@example.com\t$6$abc$hashhash\t536870912\t/var/vmail/example.com/info\n\
             log@mailonly.org\t$1$abcdefgh$0123456789abcdefghijkl\t0\t/var/vmail/mailonly.org/log\n",
        ),
        (
            "ispconfig/forwardings.tsv",
            "sales@example.com\tinfo@example.com,boss@gmail.com\talias\n\
             @example.com\tinfo@example.com\tcatchall\n\
             @shop.net\t@example.com\taliasdomain\n",
        ),
        (
            "ispconfig/databases.tsv",
            "c1shop\tmysql\tc1shopu\t*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19\n",
        ),
        ("mysql/c1shop.sql", "CREATE TABLE t (id int);\n"),
        ("mysql.sql", ""),
        ("dnszones/example.com.db", ZONE),
        (
            "cron/shopco",
            "*/5 * * * * php /var/www/clients/client1/web1/web/cron.php\n",
        ),
        ("homedir/public_html/index.php", "<?php echo 1;"),
        ("homedir/web1/blog/index.html", "blog"),
        ("homedir/web2/web/index.html", "shop"),
        (
            "homedir/mail/example.com/info/cur/1700000000.M1:2,S",
            "Subject: hi\n",
        ),
    ])
}

#[test]
fn an_ispconfig_export_becomes_the_common_model() {
    let m = read_backup(ispconfig_export().as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Ispconfig);
    assert_eq!(m.account.username, "shopco");
    assert_eq!(m.account.plan.as_deref(), Some("Gold"));
    assert_eq!(m.account.email.as_deref(), Some("owner@shop.test"));
    let d = |n: &str| m.domains.iter().find(|d| d.name == n).unwrap();
    assert_eq!(m.domains[0].name, "example.com");
    assert_eq!(d("example.com").kind, DomainKind::Main);
    assert_eq!(d("example.com").docroot.as_deref(), Some("public_html"));
    assert_eq!(d("blog.example.com").kind, DomainKind::Sub);
    assert_eq!(d("blog.example.com").docroot.as_deref(), Some("web1/blog"));
    assert_eq!(d("www2.example.com").kind, DomainKind::Sub);
    assert_eq!(
        d("www2.example.com").docroot.as_deref(),
        Some("public_html")
    );
    assert_eq!(d("shop.net").kind, DomainKind::Addon);
    assert_eq!(d("shop.net").docroot.as_deref(), Some("web2/web"));
    assert_eq!(d("example.org").kind, DomainKind::Alias);
    assert_eq!(d("mailonly.org").kind, DomainKind::Addon);
    let u = m.db_users.iter().find(|u| u.name == "c1shopu").unwrap();
    assert_eq!(
        u.password_hash.as_deref(),
        Some("*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19")
    );
    assert_eq!(u.grants[0].database, "c1shop");
    assert_eq!(m.databases.len(), 1);
    assert_eq!(m.dns_zones.len(), 1);
    assert_eq!(m.cron_jobs.len(), 1);
    assert!(m.warnings.iter().any(|w| w.code == "cron_path"));
    assert!(m.warnings.iter().any(|w| w.code == "alias_domain_skipped"));
    let info = m.mailboxes.iter().find(|b| b.local == "info").unwrap();
    assert_eq!(info.password_hash.as_deref(), Some("$6$abc$hashhash"));
    assert_eq!(info.quota_mb, Some(512));
    assert!(info.maildir.is_some());
    let log = m.mailboxes.iter().find(|b| b.local == "log").unwrap();
    assert_eq!((log.quota_mb, log.maildir.is_none()), (None, true));
    let fwd = |l: &str| m.forwarders.iter().find(|f| f.local == l).unwrap();
    assert_eq!(
        fwd("sales").destinations,
        vec!["info@example.com", "boss@gmail.com"]
    );
    assert_eq!(fwd("*").destinations, vec!["info@example.com"]);
}

/// What the panel's export script makes on an InterWorx server.
fn interworx_export() -> Vec<u8> {
    tar_gz(&[
        ("interworx/user", "exampleco\n"),
        ("interworx/home", "/home/exampleco\n"),
        ("interworx/main", "example.com\n"),
        (
            "interworx/domains.tsv",
            "blog.example.com\t/home/exampleco/example.com/html/blog\twww.blog.example.com\n\
             example.com\t/home/exampleco/example.com/html\twww.example.com example.org\n\
             shop.net\t/home/exampleco/shop.net/html\twww.shop.net\n",
        ),
        (
            "interworx/mail.tsv",
            "info\texample.com\t$1$abcdefgh$0123456789abcdefghijkl\t524288000S\n\
             ops\texample.com\t\tNOQUOTA\n",
        ),
        (
            "interworx/forwarders.tsv",
            "sales\texample.com\tinfo@example.com\n\
             sales\texample.com\tboss@gmail.com\n\
             ops\texample.com\tteam@gmail.com\tkeep\n",
        ),
        ("mysql/exampleco_wp.sql", "CREATE TABLE t (id int);\n"),
        (
            "mysql.sql",
            "GRANT ALL PRIVILEGES ON `exampleco_wp`.* TO `exampleco_u`@`localhost`;\n",
        ),
        ("cron/exampleco", "*/5 * * * * php cron.php\n"),
        ("homedir/public_html/index.php", "<?php echo 1;"),
        ("homedir/shop.net/html/index.html", "shop"),
        (
            "homedir/mail/example.com/info/cur/1700000000.M1:2,S",
            "Subject: hi\n",
        ),
    ])
}

#[test]
fn an_interworx_export_becomes_the_common_model() {
    let m = read_backup(interworx_export().as_slice(), Limits::default()).unwrap();
    assert_eq!(m.source.kind, SourceKind::Interworx);
    assert_eq!(m.account.username, "exampleco");
    assert_eq!(m.account.main_domain.as_deref(), Some("example.com"));
    let d = |n: &str| m.domains.iter().find(|d| d.name == n).unwrap();
    assert_eq!(m.domains[0].name, "example.com");
    assert_eq!(d("example.com").docroot.as_deref(), Some("public_html"));
    assert_eq!(d("blog.example.com").kind, DomainKind::Sub);
    assert_eq!(
        d("blog.example.com").docroot.as_deref(),
        Some("public_html/blog")
    );
    assert_eq!(d("shop.net").kind, DomainKind::Addon);
    assert_eq!(d("shop.net").docroot.as_deref(), Some("shop.net/html"));
    assert_eq!(d("example.org").kind, DomainKind::Alias);
    assert!(!m.domains.iter().any(|d| d.name.starts_with("www.")));
    assert_eq!(m.databases.len(), 1);
    assert_eq!(m.db_users[0].name, "exampleco_u");
    assert_eq!(m.cron_jobs.len(), 1);
    let info = m.mailboxes.iter().find(|b| b.local == "info").unwrap();
    assert_eq!(info.quota_mb, Some(500));
    assert!(info.maildir.is_some());
    let ops = m.mailboxes.iter().find(|b| b.local == "ops").unwrap();
    assert_eq!((ops.quota_mb, ops.password_hash.as_deref()), (None, None));
    let codes: Vec<&str> = m.warnings.iter().map(|w| w.code.as_str()).collect();
    for c in ["dns_not_copied", "mail_password_missing", "forward_copy"] {
        assert!(codes.contains(&c), "{c}");
    }
    let fwd = |l: &str| m.forwarders.iter().find(|f| f.local == l).unwrap();
    assert_eq!(
        fwd("sales").destinations,
        vec!["info@example.com", "boss@gmail.com"]
    );
    assert_eq!(fwd("ops").destinations, vec!["team@gmail.com"]);
}

/// Reads a real export or backup named by `BP_IMPORT_FILE` and prints its model (a check of a
/// file made on a real or stand-in server).
#[test]
#[ignore = "needs BP_IMPORT_FILE"]
fn a_backup_file_given_by_name_is_read() {
    let path = std::env::var("BP_IMPORT_FILE").expect("BP_IMPORT_FILE");
    let m = read_backup(
        std::io::BufReader::new(std::fs::File::open(path).unwrap()),
        Limits::default(),
    )
    .unwrap();
    println!("{}", serde_json::to_string_pretty(&m).unwrap());
}
