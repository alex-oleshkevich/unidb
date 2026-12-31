mod common;

use std::fs;
use std::path::PathBuf;

use common::{all, open, server};
use unidb::db::{Access, DbError, Session, Target};

const POSTGRES: &str = "UNIDB_TEST_POSTGRES";
const MYSQL: &str = "UNIDB_TEST_MYSQL";
// Made for one run: ca.pem, other.pem, signed.pem with signed.key, stranger.pem with stranger.key
const CERTS: &str = "UNIDB_TEST_CERTS";

fn certs() -> PathBuf {
    server(CERTS).into()
}

// The user "signed" has no password: only its certificate lets it in
fn signed(variable: &str, options: &str) -> String {
    let address = server(variable);
    let (scheme, rest) = address.split_once("://").unwrap();
    let place = rest.rsplit_once('@').unwrap().1;

    format!("{scheme}://signed@{place}?{options}")
}

async fn make_signed_users() {
    let postgres = open(&server(POSTGRES), Access::Write).await;
    all(&postgres, "create role signed login").await;
    let mysql = open(&server(MYSQL), Access::Write).await;
    for sql in [
        "create user if not exists 'signed'@'%' require x509",
        "grant select on shop.* to 'signed'@'%'",
    ] {
        assert!(all(&mysql, sql).await.is_complete(), "{sql}");
    }
}

async fn try_open(address: &str) -> Result<Session, DbError> {
    let (mut target, password) = Target::parse(address).unwrap();
    target.hash_certificates();
    Session::open(target, password, Access::ReadOnly).await
}

// Both engines trust the certificates of the system, and one broken entry there changes nothing.
// GIVEN servers signed by a CA that is in the system store, next to an entry that can not be parsed
// WHEN they are opened with verification on and no CA file
// THEN both connect
// AND with a CA file of another authority neither does, whatever the store holds
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn trusts_the_system_store() {
    for variable in [POSTGRES, MYSQL] {
        let address = server(variable);
        let verified = try_open(&format!("{address}?sslmode=verify-full")).await;
        assert!(verified.is_ok(), "{variable}: {:?}", verified.err());

        let other = certs().join("other.pem");
        let other = format!(
            "{address}?sslmode=verify-full&sslrootcert={}",
            other.display()
        );
        assert!(try_open(&other).await.is_err(), "{variable}");
    }
}

// A client certificate signs in on both engines, checked or not, and a wrong one does not.
// GIVEN the user "signed" that has no password and must show a certificate
// WHEN it connects with its certificate and key, without them, and with a stranger's
// THEN only its own pair is let in
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn signs_in_with_a_client_certificate() {
    make_signed_users().await;
    let pair = |name: &str| {
        let path = certs().join(name);
        let path = path.display();
        format!("sslcert={path}.pem&sslkey={path}.key")
    };

    for variable in [POSTGRES, MYSQL] {
        for mode in ["verify-full", "require"] {
            let address = signed(variable, &format!("sslmode={mode}&{}", pair("signed")));
            let session = try_open(&address).await;
            assert!(session.is_ok(), "{variable} {mode}: {:?}", session.err());
        }

        let bare = signed(variable, "sslmode=verify-full");
        assert!(try_open(&bare).await.is_err(), "{variable}");
        let stranger = signed(variable, &format!("sslmode=require&{}", pair("stranger")));
        assert!(try_open(&stranger).await.is_err(), "{variable}");
    }
}

// What is wrong with a key is told without a word of the key itself.
// GIVEN a key file with a broken header line, one with a passphrase and one that is missing
// WHEN a connection is opened with each
// THEN it fails before a password or a certificate is sent, and names the file
// AND neither the error nor its debug form holds the text of the file
#[tokio::test(flavor = "multi_thread")]
async fn never_quotes_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("ann.pem");
    fs::write(
        &cert,
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    for (name, text) in [
        ("broken.key", "-----BEGIN hunter2\nhunter2\n"),
        (
            "locked.key",
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nhunter2\n",
        ),
    ] {
        fs::write(dir.path().join(name), text).unwrap();
    }

    for engine in ["postgres", "mysql"] {
        for name in ["broken.key", "locked.key", "missing.key"] {
            let key = dir.path().join(name);
            // Nothing listens there: an error about the network would come too late
            let address = format!(
                "{engine}://ann@127.0.0.1:1/shop?sslmode=require&sslcert={}&sslkey={}",
                cert.display(),
                key.display()
            );

            let error = try_open(&address).await.err().unwrap();
            assert!(error.message.contains(name), "{engine}: {error}");
            assert!(!format!("{error:?}").contains("hunter2"), "{error:?}");
        }
    }
}
