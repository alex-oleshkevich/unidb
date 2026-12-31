use unidb::app::{Draft, Place};
use unidb::db::{Access, TlsMode};
use unidb::project::ConnectionKind;

const REMOTE: &str = "db.acme.dev";
const OTHER: &str = "db.beta.dev";

fn saved_local() -> Draft {
    Draft::new(
        "localhost",
        TlsMode::Off,
        ConnectionKind::Local,
        Access::Write,
    )
}

fn assert_guarded(draft: &Draft, case: &str) {
    assert_eq!(draft.tls, TlsMode::Verified, "{case}");
    assert_eq!(draft.kind, ConnectionKind::Production, "{case}");
    assert_eq!(draft.access, Access::ReadOnly, "{case}");
}

// What was fine for this computer never travels to another server.
// GIVEN a saved connection to localhost without TLS, local and allowed to write
// WHEN a remote address is pasted into it, and when a remote host is typed letter by letter
// THEN both are verified, production and read-only
// AND the old host typed back brings the old settings back
#[test]
fn a_remote_host_does_not_inherit_from_localhost() {
    let mut pasted = saved_local();
    pasted.paste(REMOTE, None);
    assert_guarded(&pasted, "pasted");

    let mut typed = saved_local();
    for end in 1..=REMOTE.len() {
        typed.follow(&REMOTE[..end], false);
    }
    assert_guarded(&typed, "typed");

    typed.follow("localhost", false);
    assert_eq!(typed.tls, TlsMode::Off);
    assert_eq!(typed.kind, ConnectionKind::Local);
    assert_eq!(typed.access, Access::Write);
}

// The mode one address asks for belongs to that address.
// GIVEN a new form with an address that says "sslmode=disable"
// WHEN another address without a mode is pasted, for another host and for the same one
// THEN the server is verified again
// AND the same goes for a host typed over the first one
#[test]
fn a_second_address_does_not_inherit_from_the_first() {
    for host in [OTHER, REMOTE] {
        let mut draft = saved_local();
        draft.paste(REMOTE, Some(TlsMode::Off));
        assert_eq!(draft.tls, TlsMode::Off);
        draft.paste(host, None);
        assert_guarded(&draft, host);
    }

    let mut draft = saved_local();
    draft.paste(REMOTE, Some(TlsMode::Off));
    draft.follow(OTHER, false);
    assert_guarded(&draft, "typed");
}

// An address can not take back the checking the user asked for.
// GIVEN "Verified" picked by hand, and a saved connection that is verified
// WHEN an address with "sslmode=require" or "sslmode=disable" is pasted
// THEN the connection stays verified
// AND an address that asks for more than "Not verified" gets it
#[test]
fn the_stricter_mode_wins() {
    for named in [TlsMode::Unverified, TlsMode::Off] {
        let mut picked = saved_local();
        picked.choose_tls("localhost", TlsMode::Verified);
        picked.paste(REMOTE, Some(named));
        assert_eq!(picked.tls, TlsMode::Verified, "{named:?}");

        let mut saved = Draft::new(
            REMOTE,
            TlsMode::Verified,
            ConnectionKind::Production,
            Access::ReadOnly,
        );
        saved.paste(REMOTE, Some(named));
        assert_eq!(saved.tls, TlsMode::Verified, "{named:?}");
    }

    let mut picked = saved_local();
    picked.choose_tls("localhost", TlsMode::Unverified);
    picked.paste(REMOTE, Some(TlsMode::Verified));
    assert_eq!(picked.tls, TlsMode::Verified);
}

// Only a click takes checking away: no address does, for any host.
// GIVEN a saved connection that is verified, for a remote host and for localhost
// WHEN addresses of other hosts are pasted one after another, with "sslmode=disable" and without
// THEN the connection stays verified after each
// AND Off picked by hand turns it off
#[test]
fn no_address_weakens_a_saved_connection() {
    for host in [REMOTE, "localhost"] {
        let mut draft = Draft::new(
            host,
            TlsMode::Verified,
            ConnectionKind::Production,
            Access::ReadOnly,
        );
        for (pasted, named) in [
            (OTHER, Some(TlsMode::Off)),
            ("db.gamma.dev", Some(TlsMode::Unverified)),
            ("127.0.0.1", None),
            (OTHER, Some(TlsMode::Off)),
        ] {
            draft.paste(pasted, named);
            assert_eq!(draft.tls, TlsMode::Verified, "{host} {pasted} {named:?}");
        }

        draft.choose_tls(OTHER, TlsMode::Off);
        draft.paste(OTHER, None);
        assert_eq!(draft.tls, TlsMode::Off, "{host}");
    }
}

// An address does not go below a mode picked for this computer, although that pick is not used there.
// GIVEN a new form with "Not verified" picked for localhost
// WHEN addresses of remote hosts with "sslmode=disable" are pasted one after another
// THEN TLS is "Not verified" after each, never off
// AND an address without a mode is verified
// AND Off picked for localhost does not let an address weaken a saved verified connection
#[test]
fn no_address_goes_below_a_pick_for_localhost() {
    let mut draft = saved_local();
    draft.choose_tls("localhost", TlsMode::Unverified);
    for host in [REMOTE, OTHER] {
        draft.paste(host, Some(TlsMode::Off));
        assert_eq!(draft.tls, TlsMode::Unverified, "{host}");
    }
    draft.paste(REMOTE, None);
    assert_guarded(&draft, "no mode");

    let mut saved = Draft::new(
        REMOTE,
        TlsMode::Verified,
        ConnectionKind::Production,
        Access::ReadOnly,
    );
    saved.choose_tls("localhost", TlsMode::Off);
    saved.paste(OTHER, Some(TlsMode::Off));
    assert_eq!(saved.tls, TlsMode::Verified);
}

// What the user picked stays, except that what is fine for this computer is not for another server.
// GIVEN a remote host with "Off", "Staging" and writing picked by hand
// WHEN another remote host is typed and then pasted
// THEN all three stay
// AND "Off", "Not verified", "Local" and writing picked for localhost are gone once the host is
// remote, typed or pasted, and back with a local one
#[test]
fn keeps_what_the_user_picked() {
    let mut draft = saved_local();
    draft.follow(REMOTE, false);
    draft.choose_tls(REMOTE, TlsMode::Off);
    draft.choose_kind(REMOTE, ConnectionKind::Staging);
    draft.choose_access(REMOTE, Access::Write);
    draft.follow(OTHER, false);
    draft.paste("db.gamma.dev", None);
    assert_eq!(draft.tls, TlsMode::Off);
    assert_eq!(draft.kind, ConnectionKind::Staging);
    assert_eq!(draft.access, Access::Write);

    for tls in [TlsMode::Off, TlsMode::Unverified] {
        let mut local = saved_local();
        local.choose_tls("localhost", tls);
        local.choose_kind("localhost", ConnectionKind::Local);
        local.choose_access("localhost", Access::Write);
        local.follow(REMOTE, false);
        assert_guarded(&local, "typed");
        local.follow("127.0.0.1", false);
        assert_eq!(local.tls, tls);
        assert_eq!(local.kind, ConnectionKind::Local);
        assert_eq!(local.access, Access::Write);
        local.paste(REMOTE, None);
        assert_guarded(&local, "pasted");
    }

    let mut strict = saved_local();
    strict.choose_kind("localhost", ConnectionKind::Staging);
    strict.follow(REMOTE, false);
    assert_eq!(strict.kind, ConnectionKind::Staging);
    assert_eq!(strict.access, Access::ReadOnly);
}

// A saved connection keeps its own settings while its own host is edited or pasted again.
// GIVEN a saved remote connection without checking, staging and allowed to write
// WHEN an address of the same host without a mode is pasted
// THEN nothing about safety changes
// AND a local connection that was made read-only stays read-only on another local host
#[test]
fn a_saved_connection_keeps_its_settings() {
    let mut saved = Draft::new(
        REMOTE,
        TlsMode::Unverified,
        ConnectionKind::Staging,
        Access::Write,
    );
    saved.paste("DB.acme.dev", None);
    assert_eq!(saved.tls, TlsMode::Unverified);
    assert_eq!(saved.kind, ConnectionKind::Staging);
    assert_eq!(saved.access, Access::Write);

    let mut guarded = Draft::new(
        "localhost",
        TlsMode::Off,
        ConnectionKind::Local,
        Access::ReadOnly,
    );
    guarded.follow("127.0.0.1", false);
    assert_eq!(guarded.access, Access::ReadOnly);
}

// "localhost" at the far end of a tunnel is somebody else's computer.
// GIVEN a saved connection to localhost, local and allowed to write, and a new one where the user
// has picked both
// WHEN the way through SSH is switched on
// THEN both are production and read-only, and the bytes that only cross the far end need no TLS
// AND without SSH the first one is as it was
#[test]
fn localhost_through_ssh_is_not_this_computer() {
    let far = || Place::new("localhost", Some("bastion"));
    let mut saved = saved_local();
    let mut picked = saved_local();
    picked.choose_kind("localhost", ConnectionKind::Local);
    picked.choose_access("localhost", Access::Write);
    for draft in [&mut saved, &mut picked] {
        draft.follow(far(), false);
        assert_eq!(draft.tls, TlsMode::Off);
        assert_eq!(draft.kind, ConnectionKind::Production);
        assert_eq!(draft.access, Access::ReadOnly);
    }

    saved.follow("localhost", false);
    assert_eq!(saved.kind, ConnectionKind::Local);
    assert_eq!(saved.access, Access::Write);
}

// GIVEN a saved connection through "bastion"
// WHEN the SSH host changes, and when the same one is written in capitals
// THEN only the second is still the saved one
#[test]
fn another_ssh_host_is_another_server() {
    let draft = Draft::new(
        Place::new(REMOTE, Some("bastion")),
        TlsMode::Verified,
        ConnectionKind::Staging,
        Access::Write,
    );

    assert!(draft.is_saved(Place::new(REMOTE, Some("BASTION"))));
    assert!(!draft.is_saved(Place::new(REMOTE, Some("gate"))));
    assert!(!draft.is_saved(REMOTE));
}
