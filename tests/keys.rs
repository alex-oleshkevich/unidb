use unidb::app::key_bindings;

// GPUI panics on a chord it can not parse, and that is the first thing the app does.
#[test]
fn every_chord_parses() {
    assert!(!key_bindings().is_empty());
}
