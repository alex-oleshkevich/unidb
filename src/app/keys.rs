use std::collections::BTreeMap;
use std::rc::Rc;

use gpui_kit::component::input::ShowCompletions;
use gpui_kit::component::kbd::Kbd;
use gpui_kit::{Action, App, Global, KeyBinding, KeyBindingContextPredicate, Keystroke, NoAction};

use super::{
    CloseForm, CloseTab, CloseWindow, CopyCell, FilterTree, GoToObject, MarkAll, MarkDown,
    MarkLeft, MarkRight, MarkUp, MoveColumnDown, MoveColumnUp, NewQuery, NextPage, NextPane,
    OpenFinder, OpenFolder, OpenRow, OpenScratchpad, OpenSettings, PreviousPage, Quit, ReloadRows,
    RunAll, RunStatement, SaveQuery, StopStatement, ToggleHistory, ToggleTree, ToggleValue,
};

pub struct Command {
    pub name: &'static str,
    pub label: &'static str,
    // The palette shows the last of them
    keys: &'static [&'static str],
    contexts: &'static [Option<&'static str>],
    action: fn() -> Box<dyn Action>,
}

const fn command(
    name: &'static str,
    label: &'static str,
    keys: &'static [&'static str],
    contexts: &'static [Option<&'static str>],
    action: fn() -> Box<dyn Action>,
) -> Command {
    Command {
        name,
        label,
        keys,
        contexts,
        action,
    }
}

const WINDOW: &[Option<&str>] = &[None];
const TABLE: &[Option<&str>] = &[Some("Table")];
// The editor binds Ctrl+Enter to a new line, so its own context has to win
const QUERY: &[Option<&str>] = &[Some("Query"), Some("Query > Input")];
const EDITORS: &[Option<&str>] = &[Some("Query > Input"), Some("Table > Input")];

pub static COMMANDS: [Command; 22] = [
    command(
        "command_palette",
        "Command palette",
        &["secondary-k", "secondary-shift-p"],
        WINDOW,
        || Box::new(OpenFinder),
    ),
    command(
        "go_to_object",
        "Go to table or query",
        &["secondary-p"],
        WINDOW,
        || Box::new(GoToObject),
    ),
    command("run", "Run", &["secondary-enter"], QUERY, || {
        Box::new(RunStatement)
    }),
    command(
        "run_all",
        "Run all",
        &["secondary-shift-enter"],
        QUERY,
        || Box::new(RunAll),
    ),
    command("stop", "Stop", &["secondary-."], WINDOW, || {
        Box::new(StopStatement)
    }),
    // Ctrl on macOS too: Cmd+Space opens Spotlight
    command("complete", "Complete", &["ctrl-space"], EDITORS, || {
        Box::new(ShowCompletions)
    }),
    command("new_query", "New query", &["secondary-t"], WINDOW, || {
        Box::new(NewQuery)
    }),
    command("save_query", "Save query", &["secondary-s"], WINDOW, || {
        Box::new(SaveQuery)
    }),
    command(
        "scratchpad",
        "Scratchpad",
        &["secondary-shift-s"],
        WINDOW,
        || Box::new(OpenScratchpad),
    ),
    command("close_tab", "Close tab", &["secondary-w"], WINDOW, || {
        Box::new(CloseTab)
    }),
    command("next_page", "Next page", &["alt-pagedown"], TABLE, || {
        Box::new(NextPage)
    }),
    command(
        "previous_page",
        "Previous page",
        &["alt-pageup"],
        TABLE,
        || Box::new(PreviousPage),
    ),
    command("reload_rows", "Reload rows", &["f5"], TABLE, || {
        Box::new(ReloadRows)
    }),
    command(
        "filter_tables",
        "Filter tables",
        &["secondary-shift-f"],
        WINDOW,
        || Box::new(FilterTree),
    ),
    command("databases", "Databases", &["secondary-b"], WINDOW, || {
        Box::new(ToggleTree)
    }),
    command("history", "History", &[], WINDOW, || {
        Box::new(ToggleHistory)
    }),
    command("value", "Value", &["secondary-alt-b"], WINDOW, || {
        Box::new(ToggleValue)
    }),
    command("next_pane", "Next pane", &["f6"], WINDOW, || {
        Box::new(NextPane)
    }),
    command(
        "open_folder",
        "Open folder",
        &["secondary-o"],
        WINDOW,
        || Box::new(OpenFolder),
    ),
    command("settings", "Settings", &["secondary-,"], WINDOW, || {
        Box::new(OpenSettings)
    }),
    command("close_window", "Close window", &[], WINDOW, || {
        Box::new(CloseWindow)
    }),
    command("quit", "Quit", &["secondary-q"], WINDOW, || Box::new(Quit)),
];

// The keys the user chose, by the name of the command
pub type ChosenKeys = BTreeMap<String, String>;

// The kit's keys and our own that no command moves: a command can not have any of them
struct BoundKeys {
    kit: Vec<KeyBinding>,
    fixed: Vec<KeyBinding>,
}

impl Global for BoundKeys {}

impl Command {
    pub fn keys(&self, chosen: &ChosenKeys, cx: &App) -> Vec<Keystroke> {
        let place = COMMANDS.iter().position(|it| it.name == self.name);
        place
            .and_then(|place| resolve(chosen, cx).into_iter().nth(place))
            .unwrap_or_default()
    }

    fn own_keys(&self, cx: &App) -> Vec<Keystroke> {
        self.keys.iter().filter_map(|key| parse(key, cx)).collect()
    }

    // A chord the file has wrong is no chord
    fn saved(&self, chosen: &ChosenKeys, cx: &App) -> Option<Keystroke> {
        chosen.get(self.name).and_then(|key| parse(key, cx))
    }

    fn meets(&self, other: &Command) -> bool {
        let area = |context: &Option<&'static str>| {
            context.and_then(|context| context.split(" > ").next())
        };

        self.contexts.iter().map(area).any(|own| {
            other
                .contexts
                .iter()
                .map(area)
                .any(|others| own.is_none() || others.is_none() || own == others)
        })
    }
}

fn parse(key: &str, cx: &App) -> Option<Keystroke> {
    // A binding would take it for two keys, one after the other
    if key.contains(char::is_whitespace) {
        return None;
    }

    Keystroke::parse_with_os(key, cx.platform_info().os).ok()
}

pub fn written(key: &Keystroke, cx: &App) -> String {
    key.unparse(cx.platform_info().os)
}

// A plain letter would take itself away from every text field
fn is_usable(key: &Keystroke) -> bool {
    let modifiers = &key.modifiers;
    let is_function_key = key
        .key
        .strip_prefix('f')
        .is_some_and(|number| number.parse::<u8>().is_ok());

    !key.is_modifier_key()
        && (modifiers.control || modifiers.alt || modifiers.platform || is_function_key)
}

fn is_same(key: &Keystroke, other: &Keystroke) -> bool {
    key.modifiers == other.modifiers && key.key == other.key
}

// Every command's keys, in the order of `COMMANDS`. A saved one that is not used is held by another command in this answer
pub fn resolve(chosen: &ChosenKeys, cx: &App) -> Vec<Vec<Keystroke>> {
    let defaults: Vec<_> = COMMANDS.iter().map(|it| it.own_keys(cx)).collect();
    let wanted: Vec<Option<Keystroke>> = COMMANDS
        .iter()
        .map(|it| {
            it.saved(chosen, cx)
                .filter(|key| refused_by_bindings(it, key, cx).is_none())
        })
        .collect();
    let held = |saved: &[Option<Keystroke>], place: usize, key: &Keystroke| {
        let keys = match &saved[place] {
            Some(saved) => std::slice::from_ref(saved),
            None => &defaults[place],
        };
        keys.iter().any(|taken| is_same(taken, key))
    };
    let rivals = |place: usize| {
        (0..COMMANDS.len())
            .filter(move |other| *other != place && COMMANDS[*other].meets(&COMMANDS[place]))
    };

    // A default holds against a saved key, and of two saved ones the earlier holds
    let mut saved = wanted.clone();
    loop {
        let lost = |with_saved: bool| {
            (0..COMMANDS.len()).find(|place| {
                saved[*place].as_ref().is_some_and(|key| {
                    rivals(*place).any(|other| {
                        let counts = match saved[other] {
                            Some(_) => with_saved && other < *place,
                            None => !with_saved,
                        };
                        counts && held(&saved, other, key)
                    })
                })
            })
        };
        let Some(lost) = lost(false).or_else(|| lost(true)) else {
            break;
        };
        saved[lost] = None;
    }

    // What lost to a command that has since lost itself gets its key after all
    while let Some((place, key)) = wanted.iter().enumerate().find_map(|(place, key)| {
        let key = key.as_ref().filter(|_| saved[place].is_none())?;
        let is_free = !rivals(place).any(|other| held(&saved, other, key));
        is_free.then(|| (place, key.clone()))
    }) {
        saved[place] = Some(key);
    }

    saved
        .into_iter()
        .zip(defaults)
        .map(|(saved, own)| saved.map_or(own, |key| vec![key]))
        .collect()
}

// What holds for a key whatever the other commands have
fn refused_by_bindings(command: &Command, key: &Keystroke, cx: &App) -> Option<String> {
    if !is_usable(key) {
        return Some("Use Ctrl, Alt or a function key".to_string());
    }
    // The editor has some of the keys that commands come with
    if command.own_keys(cx).iter().any(|own| is_same(own, key)) {
        return None;
    }

    let bound = cx.try_global::<BoundKeys>()?;
    let action = (command.action)();
    let taken: Vec<&KeyBinding> = bound
        .kit
        .iter()
        .chain(&bound.fixed)
        // NoAction only holds a key back from a field, and a binding of the same action is no rival
        .filter(|it| !it.action().partial_eq(&NoAction) && !it.action().partial_eq(action.as_ref()))
        .filter(|it| matches!(it.keystrokes(), [taken, ..] if is_same(taken.inner(), key)))
        .collect();

    taken.first().map(|first| taken_by(&label(first, &taken)))
}

// A clipboard key goes by its name, another key of the editor by the editor's
fn label(first: &KeyBinding, taken: &[&KeyBinding]) -> String {
    const EDITS: [&str; 6] = ["Copy", "Cut", "Paste", "Select all", "Undo", "Redo"];
    let input = KeyBindingContextPredicate::Identifier("Input".into());

    let edit = taken
        .iter()
        .map(|it| words(it.action().name()))
        .find(|it| EDITS.contains(&it.as_str()));
    match edit {
        Some(edit) => edit,
        None if taken
            .iter()
            .any(|it| it.predicate().as_deref() == Some(&input)) =>
        {
            "The text editor".to_string()
        }
        None => words(first.action().name()),
    }
}

// "input::SelectAll" reads "Select all"
fn words(action: &str) -> String {
    let name = action.rsplit(':').next().unwrap_or(action);
    let mut words = String::new();
    for letter in name.chars() {
        if letter.is_uppercase() && !words.is_empty() {
            words.push(' ');
            words.extend(letter.to_lowercase());
        } else {
            words.push(letter);
        }
    }

    words
}

fn taken_by(label: &str) -> String {
    format!("{label} has this key")
}

// Why the command can not have this key
pub fn problem(
    command: &Command,
    key: &Keystroke,
    chosen: &ChosenKeys,
    cx: &App,
) -> Option<String> {
    refused_by_bindings(command, key, cx)
        // Who has it now, and who would still have it once it is saved
        .or_else(|| holder(command, key, &resolve(chosen, cx)))
        .or_else(|| {
            let mut with = chosen.clone();
            with.insert(command.name.to_string(), written(key, cx));
            holder(command, key, &resolve(&with, cx))
        })
}

// Another command that has the key, among the keys of all of them
fn holder(command: &Command, key: &Keystroke, keys: &[Vec<Keystroke>]) -> Option<String> {
    COMMANDS
        .iter()
        .zip(keys)
        .filter(|(other, _)| other.name != command.name && other.meets(command))
        .find(|(_, keys)| keys.iter().any(|taken| is_same(taken, key)))
        .map(|(other, _)| taken_by(other.label))
}

// Why the command does not have the key that is saved for it; `keys` is what `resolve` gave
pub fn ignored(
    command: &Command,
    chosen: &ChosenKeys,
    keys: &[Vec<Keystroke>],
    cx: &App,
) -> Option<String> {
    chosen.get(command.name)?;
    let Some(key) = command.saved(chosen, cx) else {
        return Some("The saved key is not a key".to_string());
    };
    let place = COMMANDS.iter().position(|it| it.name == command.name)?;
    if keys.get(place)?.iter().any(|it| is_same(it, &key)) {
        return None;
    }

    let reason = refused_by_bindings(command, &key, cx).or_else(|| holder(command, &key, keys))?;

    Some(format!("{} is not used: {reason}", Kbd::format(&key)))
}

fn fixed_bindings(cx: &App) -> Vec<KeyBinding> {
    let fixed = [
        ("secondary-c", CopyCell.boxed_clone(), "Query > DataTable"),
        ("secondary-c", CopyCell.boxed_clone(), "Table > DataTable"),
        ("shift-up", MarkUp.boxed_clone(), "DataTable"),
        ("shift-down", MarkDown.boxed_clone(), "DataTable"),
        ("shift-left", MarkLeft.boxed_clone(), "DataTable"),
        ("shift-right", MarkRight.boxed_clone(), "DataTable"),
        ("secondary-a", MarkAll.boxed_clone(), "DataTable"),
        ("enter", OpenRow.boxed_clone(), "Tree"),
        ("escape", FilterTree.boxed_clone(), "TreeFilter"),
        ("escape", CloseForm.boxed_clone(), "ConnectionForm"),
        // The dialog takes these itself: a field does not tell a held key from a pressed one
        ("enter", NoAction.boxed_clone(), "Guarded > Input"),
        ("shift-enter", NoAction.boxed_clone(), "Guarded > Input"),
        ("secondary-enter", NoAction.boxed_clone(), "Guarded > Input"),
        ("alt-up", MoveColumnUp.boxed_clone(), "ColumnOrder"),
        ("alt-down", MoveColumnDown.boxed_clone(), "ColumnOrder"),
        ("escape", CloseWindow.boxed_clone(), "Settings"),
        ("secondary-w", CloseWindow.boxed_clone(), "Settings"),
    ];

    fixed
        .into_iter()
        .filter_map(|(key, action, context)| bind(key, action, Some(context), cx))
        .collect()
}

fn command_bindings(chosen: &ChosenKeys, cx: &App) -> Vec<KeyBinding> {
    let mut bindings = Vec::new();
    for (command, keys) in COMMANDS.iter().zip(resolve(chosen, cx)) {
        for key in keys {
            let key = written(&key, cx);
            for context in command.contexts {
                bindings.extend(bind(&key, (command.action)(), *context, cx));
            }
        }
    }

    bindings
}

fn bind(key: &str, action: Box<dyn Action>, context: Option<&str>, cx: &App) -> Option<KeyBinding> {
    let context = match context {
        Some(context) => Some(Rc::new(KeyBindingContextPredicate::parse(context).ok()?)),
        None => None,
    };

    KeyBinding::load(key, action, context, false, None, cx).ok()
}

pub fn start(cx: &mut App) {
    let kit = cx.key_bindings().borrow().bindings().cloned().collect();
    let fixed = fixed_bindings(cx);
    cx.set_global(BoundKeys { kit, fixed });
    apply(&ChosenKeys::new(), cx);
}

pub fn apply(chosen: &ChosenKeys, cx: &mut App) {
    let bound = cx.global::<BoundKeys>();
    let (kit, fixed) = (bound.kit.clone(), bound.fixed.clone());
    let own = command_bindings(chosen, cx);
    cx.clear_key_bindings();
    cx.bind_keys(kit);
    cx.bind_keys(own);
    cx.bind_keys(fixed);
}
