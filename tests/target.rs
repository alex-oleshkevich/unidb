use std::path::PathBuf;

use secrecy::ExposeSecret as _;
use unidb::db::{CertFile, Server, Target, TargetError, Tls, TlsMode, names_tls};

// A pasted address fills in the whole connection, with the escaped password decoded.
// GIVEN "postgres://ann:p%40ss@db.acme.dev:6432/shop?sslmode=verify-full"
// WHEN it is parsed
// THEN the host, port, user, database and TLS mode are the ones in the address
// AND the password is "p@ss"
#[test]
fn reads_a_server_address() {
    let (target, password) =
        Target::parse("postgres://ann:p%40ss@db.acme.dev:6432/shop?sslmode=verify-full").unwrap();

    assert_eq!(
        target,
        Target::Postgres(Server {
            host: "db.acme.dev".into(),
            port: 6432,
            user: "ann".into(),
            database: Some("shop".into()),
            tls: Tls::Verified { ca: None },
            client_cert: None,
        })
    );
    assert_eq!(password.unwrap().expose_secret(), "p@ss");
}

// A remote server is checked unless the address says otherwise; a local one needs no TLS.
// GIVEN addresses without a TLS mode
// WHEN they are parsed
// THEN "db.acme.dev" is verified and "localhost" is plain
#[test]
fn verifies_a_remote_server_by_default() {
    let tls = |address| match Target::parse(address).unwrap().0 {
        Target::MySql(server) => server.tls,
        target => panic!("{target:?}"),
    };

    assert_eq!(
        tls("mysql://ann@db.acme.dev/shop"),
        Tls::Verified { ca: None }
    );
    assert_eq!(tls("mysql://ann@localhost/shop"), Tls::Off);
}

// A CA file in the address is always used, never dropped in silence.
// GIVEN "sslrootcert=ca.pem" next to each mode that does not ask for a check by itself
// WHEN the address is parsed
// THEN the server is verified against "ca.pem"
#[test]
fn a_ca_file_turns_verification_on() {
    for mode in ["allow", "prefer", "require"] {
        let address = format!("postgres://ann@db.acme.dev/shop?sslmode={mode}&sslrootcert=ca.pem");
        let Target::Postgres(server) = Target::parse(&address).unwrap().0 else {
            panic!("{address}");
        };

        let ca = Some(CertFile::named(PathBuf::from("ca.pem")));
        assert_eq!(server.tls, Tls::Verified { ca }, "{mode}");
    }
}

// A client certificate in the address is used with its key, and never sent without TLS.
// GIVEN an address with "sslcert=ann.pem&sslkey=ann.key"
// WHEN it is parsed for a remote host, for localhost and with "sslmode=disable"
// THEN both files are taken and the server is verified, even on localhost
// AND without TLS there is no certificate
// AND a certificate without its key is an error
#[test]
fn reads_a_client_certificate() {
    let server = |address: &str| match Target::parse(address).unwrap().0 {
        Target::MySql(server) => server,
        target => panic!("{target:?}"),
    };

    for host in ["db.acme.dev", "localhost"] {
        let server = server(&format!(
            "mysql://ann@{host}/shop?ssl-cert=ann.pem&ssl-key=ann.key"
        ));
        let client_cert = server.client_cert.unwrap();
        assert_eq!(client_cert.cert.path, PathBuf::from("ann.pem"));
        assert_eq!(client_cert.key, PathBuf::from("ann.key"));
        assert_eq!(server.tls, Tls::Verified { ca: None }, "{host}");
    }
    let plain = server("mysql://ann@db/shop?sslcert=ann.pem&sslkey=ann.key&sslmode=disable");
    assert_eq!(plain.client_cert, None);
    assert_eq!(
        Target::parse("mysql://ann@db/shop?sslcert=ann.pem").unwrap_err(),
        TargetError::HalfClientCert
    );
}

// The connection form follows the host only while nobody asked for a TLS mode.
// GIVEN the hosts a person can type and addresses with and without a TLS mode
// WHEN the default is asked for
// THEN a remote host is verified; localhost, a loopback address and a socket folder are plain
// AND an address counts as a choice only when it names TLS
#[test]
fn knows_a_choice_from_a_default() {
    for host in ["db.acme.dev", "10.0.0.7", "localhost.evil.dev"] {
        assert_eq!(TlsMode::default_for(host), TlsMode::Verified, "{host}");
    }
    for host in ["localhost", "127.0.0.1", "::1", "/run/postgresql", ""] {
        assert_eq!(TlsMode::default_for(host), TlsMode::Off, "{host}");
    }

    assert!(names_tls("postgres://ann@db/shop?sslmode=disable"));
    assert!(names_tls("mysql://ann@db/shop?ssl-ca=ca.pem"));
    assert!(!names_tls("postgres://ann@db/shop?connect_timeout=5"));
}

// Reading an address opens no file, so a slow disk can not stop the form.
// GIVEN an address that names a CA file which exists
// WHEN it is parsed, and when its certificates are hashed afterwards
// THEN the file has no hash at first and has one then
#[test]
fn parsing_reads_no_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, "a certificate").unwrap();
    let address = format!(
        "postgres://ann@db.acme.dev/shop?sslrootcert={}",
        ca.display()
    );

    let mut target = Target::parse(&address).unwrap().0;
    let is_hashed = |target: &Target| match &target.server().unwrap().tls {
        Tls::Verified { ca: Some(ca) } => ca.sha256.is_some(),
        tls => panic!("{tls:?}"),
    };
    assert!(!is_hashed(&target));

    target.hash_certificates();
    assert!(is_hashed(&target));
}

// Anything without a scheme is a SQLite file.
// GIVEN "./till.db"
// WHEN it is parsed
// THEN it is the SQLite file "./till.db"
#[test]
fn reads_a_file_path() {
    let (target, password) = Target::parse("./till.db").unwrap();

    assert_eq!(target, Target::Sqlite(PathBuf::from("./till.db")));
    assert!(password.is_none());
}

// A server address without its scheme is not the name of a file: the name stands in the window title.
// GIVEN "ann:hunter2@db/shop" and "host=db Password = hunter2"
// WHEN they are parsed
// THEN they are refused, and the text does not hold "hunter2"
// AND "./ann:hunter2@db" is a file, and so is "ann@home.db"
#[test]
fn asks_for_the_scheme_of_a_server() {
    for address in ["ann:hunter2@db/shop", "host=db Password = hunter2"] {
        let error = Target::parse(address).unwrap_err();
        assert_eq!(error, TargetError::NoScheme);
        assert!(!error.to_string().contains("hunter2"));
    }
    for path in ["./ann:hunter2@db", "ann@home.db"] {
        assert_eq!(Target::parse(path).unwrap().0, Target::Sqlite(path.into()));
    }
}

// A password never shows up in debug output.
// GIVEN an address with the password "hunter2"
// WHEN the parsed result is printed for debugging
// THEN the text does not hold "hunter2"
#[test]
fn hides_the_password() {
    let parsed = Target::parse("mysql://ann:hunter2@localhost/shop").unwrap();

    assert!(!format!("{parsed:?}").contains("hunter2"));
}

#[test]
fn refuses_what_it_cannot_open() {
    let error = |address| Target::parse(address).unwrap_err();

    assert_eq!(
        error("oracle://a@b/c"),
        TargetError::Scheme("oracle".into())
    );
    assert_eq!(error("postgres://localhost/shop"), TargetError::NoUser);
    assert_eq!(
        error("postgres://a@b/c?sslmode=off"),
        TargetError::TlsMode("off".into())
    );
}
