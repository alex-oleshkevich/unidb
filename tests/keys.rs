use std::collections::BTreeMap;

use gpui_kit::{App, Keystroke, TestAppContext};
use unidb::app::keys::{self, COMMANDS, ChosenKeys, problem};

// The taken keys are the bound ones, so the kit and the app bind theirs first
fn bound(cx: &mut TestAppContext, test: impl FnOnce(&mut App)) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        keys::start(cx);
        test(cx);
    });
}

// A command whose default key does not parse, or that has the key of another one, can not be run.
// GIVEN the commands with their own keys
// WHEN each key is checked against all the others
// THEN every key parses and none is taken twice
#[gpui_kit::test]
fn default_keys_do_not_meet(cx: &mut TestAppContext) {
    bound(cx, |cx| {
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

// A key that is taken names what has it.
// GIVEN Save query moved to F9 by the user
// WHEN Run asks for F9, for a plain letter, for Ctrl+C, for Shift+F10 and for the free F8
// THEN the first names Save query, the next three are refused, and the last is given
#[gpui_kit::test]
fn a_taken_key_names_its_command(cx: &mut TestAppContext) {
    bound(cx, |cx| {
        let chosen = BTreeMap::from([("save_query".to_string(), "f9".to_string())]);
        let run = COMMANDS.iter().find(|it| it.name == "run").unwrap();
        let ask = |key: &str| {
            let key = Keystroke::parse_with_os(key, cx.platform_info().os).unwrap();
            problem(run, &key, &chosen, cx)
        };

        assert_eq!(ask("f9").as_deref(), Some("Save query has this key"));
        assert!(ask("r").is_some());
        assert_eq!(ask("secondary-c").as_deref(), Some("Copy has this key"));
        assert_eq!(
            ask("shift-f10").as_deref(),
            Some("Show context menu has this key")
        );
        assert_eq!(ask("f8"), None);
        // Save query left this one
        assert_eq!(ask("secondary-s"), None);
    });
}

// The file of the keys can not take Paste away, nor make it run SQL.
// GIVEN a file that gives Run the key of Paste
// WHEN the keys of Run are read
// THEN it has its own ones
#[gpui_kit::test]
fn a_fixed_key_in_the_file_is_no_key(cx: &mut TestAppContext) {
    bound(cx, |cx| {
        let chosen = BTreeMap::from([("run".to_string(), "secondary-v".to_string())]);
        let run = COMMANDS.iter().find(|it| it.name == "run").unwrap();

        assert_eq!(run.keys(&chosen, cx), run.keys(&BTreeMap::new(), cx));
    });
}

// The file refuses every key the window refuses, so one check serves both.
// GIVEN each command and the keys of Order columns, the editor, a table, a menu and another command
// WHEN the window refuses a key and the file gives the command that key anyway
// THEN the command keeps its own keys
#[gpui_kit::test]
fn the_file_refuses_what_the_window_refuses(cx: &mut TestAppContext) {
    bound(cx, |cx| {
        let none = BTreeMap::new();
        for command in &COMMANDS {
            let own = command.keys(&none, cx);
            for text in [
                "alt-up",
                "alt-down",
                "secondary-]",
                "secondary-z",
                "shift-f10",
                "secondary-p",
                "r",
            ] {
                let key = Keystroke::parse_with_os(text, cx.platform_info().os).unwrap();
                if own.contains(&key) {
                    continue;
                }

                let refused = problem(command, &key, &none, cx);
                assert!(refused.is_some(), "{} takes {text}", command.name);
                let chosen = BTreeMap::from([(command.name.to_string(), text.to_string())]);
                assert_eq!(command.keys(&chosen, cx), own, "{} {text}", command.name);
            }
        }
    });
}

// A saved key that is now refused leaves the command its own one, and Settings says why.
// GIVEN a file that gives Run the editor's Ctrl+], Stop the Alt+Up of Order columns, and History
//       and Value the same F9
// WHEN the keys are read
// THEN Run and Stop have their own keys, History has F9, and each refused one says what has it
#[gpui_kit::test]
fn a_saved_key_that_is_taken_gives_way(cx: &mut TestAppContext) {
    bound(cx, |cx| {
        let chosen: ChosenKeys = [
            ("run", "secondary-]"),
            ("stop", "alt-up"),
            ("history", "f9"),
            ("value", "f9"),
        ]
        .map(|(name, key)| (name.to_string(), key.to_string()))
        .into();
        let none = ChosenKeys::new();
        let command = |name: &str| COMMANDS.iter().find(|it| it.name == name).unwrap();
        let resolved = keys::resolve(&chosen, cx);
        let reason =
            |name: &str| keys::ignored(command(name), &chosen, &resolved, cx).unwrap_or_default();

        for name in ["run", "stop", "value"] {
            assert_eq!(
                command(name).keys(&chosen, cx),
                command(name).keys(&none, cx)
            );
        }
        assert_eq!(command("history").keys(&chosen, cx).len(), 1);
        assert!(reason("run").ends_with("The text editor has this key"));
        assert!(reason("stop").ends_with("Move column up has this key"));
        assert!(reason("value").ends_with("History has this key"));
        assert_eq!(
            keys::ignored(command("history"), &chosen, &resolved, cx),
            None
        );
        let chord = ChosenKeys::from([("run".to_string(), "ctrl-k ctrl-s".to_string())]);
        let resolved = keys::resolve(&chord, cx);
        assert!(keys::ignored(command("run"), &chord, &resolved, cx).is_some());
    });
}

// A key another command left can be saved for a new one.
// GIVEN a file that moves Save query to F9 and gives Databases the Ctrl+S it left
// WHEN the keys are read
// THEN both have the saved ones
#[gpui_kit::test]
fn a_freed_key_can_be_taken(cx: &mut TestAppContext) {
    bound(cx, |cx| {
        let chosen: ChosenKeys = [("databases", "secondary-s"), ("save_query", "f9")]
            .map(|(name, key)| (name.to_string(), key.to_string()))
            .into();

        for (name, key) in &chosen {
            let command = COMMANDS.iter().find(|it| it.name == name.as_str()).unwrap();
            let key = Keystroke::parse_with_os(key, cx.platform_info().os).unwrap();

            assert_eq!(command.keys(&chosen, cx), vec![key], "{name}");
        }
    });
}

// A saved key that is not used always has a holder to name, also among three commands where the
// first and the last do not meet.
// GIVEN a file that gives any three commands F9
// WHEN the keys are read
// THEN each of the three has F9, or Settings says why not
// AND the window refuses F9 for a command exactly when saving it would not give it
#[gpui_kit::test]
fn every_unused_saved_key_says_why(cx: &mut TestAppContext) {
    bound(cx, |cx| {
        let f9 = Keystroke::parse_with_os("f9", cx.platform_info().os).unwrap();
        let file = |places: &[usize]| -> ChosenKeys {
            places
                .iter()
                .map(|place| (COMMANDS[*place].name.to_string(), "f9".to_string()))
                .collect()
        };
        let has =
            |place: usize, chosen: &ChosenKeys| COMMANDS[place].keys(chosen, cx) == [f9.clone()];

        for first in 0..COMMANDS.len() {
            for second in first + 1..COMMANDS.len() {
                let two = file(&[first, second]);
                for (third, command) in COMMANDS.iter().enumerate() {
                    if third == first || third == second {
                        continue;
                    }

                    let chosen = file(&[first, second, third]);
                    let resolved = keys::resolve(&chosen, cx);
                    for place in [first, second, third] {
                        let reason = keys::ignored(&COMMANDS[place], &chosen, &resolved, cx);
                        assert_eq!(has(place, &chosen), reason.is_none(), "{chosen:?}");
                    }
                    if problem(command, &f9, &two, cx).is_none() {
                        assert!(has(third, &chosen), "{chosen:?}");
                    }
                }
            }
        }
    });
}

// Run all can not take the editor's Ctrl+Enter, also after Run left it.
// GIVEN a file that moves Run to F8
// WHEN Run all asks for Ctrl+Enter
// THEN it is refused
#[gpui_kit::test]
fn a_left_key_of_the_editor_stays_taken(cx: &mut TestAppContext) {
    bound(cx, |cx| {
        let chosen = ChosenKeys::from([("run".to_string(), "f8".to_string())]);
        let run_all = COMMANDS.iter().find(|it| it.name == "run_all").unwrap();
        let key = Keystroke::parse_with_os("secondary-enter", cx.platform_info().os).unwrap();

        assert_eq!(
            problem(run_all, &key, &chosen, cx).as_deref(),
            Some("The text editor has this key")
        );
    });
}
