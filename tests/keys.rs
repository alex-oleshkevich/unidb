use std::collections::BTreeMap;

use gpui_kit::{Keystroke, TestAppContext};
use unidb::app::keys::{COMMANDS, problem};

// A command whose default key does not parse, or that has the key of another one, can not be run.
// GIVEN the commands with their own keys
// WHEN each key is checked against all the others
// THEN every key parses and none is taken twice
#[gpui_kit::test]
fn default_keys_do_not_meet(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let none = BTreeMap::new();
        for command in &COMMANDS {
            for key in command.keys(&none, cx) {
                assert_eq!(problem(command, &key, &none, cx), None, "{}", command.name);
            }
        }
        let palette = &COMMANDS[0];
        assert_eq!(palette.keys(&none, cx).len(), 2);
    });
}

// A key that is taken names the command that has it.
// GIVEN Stop moved to F9 by the user
// WHEN Run asks for F9, for a plain letter, for Ctrl+C, for Shift+F10 and for the free F8
// THEN the first names Stop, the next three are refused, and the last is given
#[gpui_kit::test]
fn a_taken_key_names_its_command(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let chosen = BTreeMap::from([("stop".to_string(), "f9".to_string())]);
        let run = COMMANDS.iter().find(|it| it.name == "run").unwrap();
        let ask = |key: &str| {
            let key = Keystroke::parse_with_os(key, cx.platform_info().os).unwrap();
            problem(run, &key, &chosen, cx)
        };

        assert_eq!(ask("f9").as_deref(), Some("Stop has this key"));
        assert!(ask("r").is_some());
        assert_eq!(ask("secondary-c").as_deref(), Some("Copy has this key"));
        assert_eq!(ask("shift-f10").as_deref(), Some("Open menu has this key"));
        assert_eq!(ask("f8"), None);
        // Stop left this one
        assert_eq!(ask("secondary-."), None);
    });
}

// The file of the keys can not take Paste away, nor make it run SQL.
// GIVEN a file that gives Run the key of Paste
// WHEN the keys of Run are read
// THEN it has its own ones
#[gpui_kit::test]
fn a_fixed_key_in_the_file_is_no_key(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let chosen = BTreeMap::from([("run".to_string(), "secondary-v".to_string())]);
        let run = COMMANDS.iter().find(|it| it.name == "run").unwrap();

        assert_eq!(run.keys(&chosen, cx), run.keys(&BTreeMap::new(), cx));
    });
}
