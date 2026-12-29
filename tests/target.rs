use std::path::PathBuf;

use secrecy::ExposeSecret as _;
use unidb::db::{CaFile, Server, Target, TargetError, Tls};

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

        let ca = Some(CaFile::new(PathBuf::from("ca.pem")));
        assert_eq!(server.tls, Tls::Verified { ca }, "{mode}");
    }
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
