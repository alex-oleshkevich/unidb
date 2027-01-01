use std::collections::BTreeMap;
use std::rc::Rc;

use gpui_kit::component::input::ShowCompletions;
use gpui_kit::{Action, App, Global, KeyBinding, KeyBindingContextPredicate, Keystroke, NoAction};

use super::{
    CloseForm, CloseTab, CloseWindow, CopyCell, FilterTree, GoToObject, MarkAll, MarkDown,
    MarkLeft, MarkRight, MarkUp, NewQuery, NextPage, NextPane, OpenFinder, OpenFolder, OpenRow,
    OpenScratchpad, OpenSettings, PreviousPage, Quit, ReloadRows, RunAll, RunStatement, SaveQuery,
    StopStatement, ToggleHistory, ToggleTree, ToggleValue,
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

// Editing text and rows works everywhere, so these stay where they are
const FIXED: [(&str, &str); 8] = [
    ("secondary-c", "Copy"),
    ("secondary-x", "Cut"),
    ("secondary-v", "Paste"),
    ("secondary-a", "Select all"),
    ("secondary-z", "Undo"),
    ("secondary-shift-z", "Redo"),
    ("secondary-y", "Redo"),
    ("shift-f10", "Open menu"),
];

// The keys the user chose, by the name of the command
pub type ChosenKeys = BTreeMap<String, String>;

// The kit's own keys: clearing ours clears them too
struct KitKeys(Vec<KeyBinding>);

impl Global for KitKeys {}

impl Command {
    // A chord the file has wrong is no chord
    pub fn keys(&self, chosen: &ChosenKeys, cx: &App) -> Vec<Keystroke> {
        let own = chosen
            .get(self.name)
            .and_then(|key| parse(key, cx))
            .filter(|key| is_usable(key) && fixed(key, cx).is_none());
        match own {
            Some(key) => vec![key],
            None => self.keys.iter().filter_map(|key| parse(key, cx)).collect(),
        }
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

fn fixed(key: &Keystroke, cx: &App) -> Option<&'static str> {
    FIXED
        .iter()
        .find(|(taken, _)| parse(taken, cx).is_some_and(|taken| is_same(&taken, key)))
        .map(|(_, label)| *label)
}

// Why the command can not have this key
pub fn problem(
    command: &Command,
    key: &Keystroke,
    chosen: &ChosenKeys,
    cx: &App,
) -> Option<String> {
    if !is_usable(key) {
        return Some("Use Ctrl, Alt or a function key".to_string());
    }

    let other = COMMANDS
        .iter()
        .filter(|other| other.name != command.name && other.meets(command))
        .find(|other| {
            other
                .keys(chosen, cx)
                .iter()
                .any(|taken| is_same(taken, key))
        })
        .map(|other| other.label);
    let is_own = command
        .keys(&ChosenKeys::new(), cx)
        .iter()
        .any(|own| is_same(own, key));
    let wins = command
        .contexts
        .iter()
        .flatten()
        .any(|context| context.ends_with("Input"));
    let editor = (!is_own && !wins && is_in_editor(key, cx)).then_some("The text editor");

    fixed(key, cx)
        .or(other)
        .or(editor)
        .map(|label| format!("{label} has this key"))
}

// While text is edited, one key can not do both
fn is_in_editor(key: &Keystroke, cx: &App) -> bool {
    let input = KeyBindingContextPredicate::Identifier("Input".into());

    cx.try_global::<KitKeys>().is_some_and(|kit| {
        kit.0.iter().any(|binding| {
            binding.predicate().as_deref() == Some(&input)
                && matches!(binding.keystrokes(), [taken] if is_same(taken.inner(), key))
        })
    })
}

fn bindings(chosen: &ChosenKeys, cx: &App) -> Vec<KeyBinding> {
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
        ("escape", CloseWindow.boxed_clone(), "Settings"),
        ("secondary-w", CloseWindow.boxed_clone(), "Settings"),
    ];
    let mut bindings = Vec::new();
    for command in &COMMANDS {
        for key in command.keys(chosen, cx) {
            let key = written(&key, cx);
            for context in command.contexts {
                bindings.extend(bind(&key, (command.action)(), *context, cx));
            }
        }
    }
    for (key, action, context) in fixed {
        bindings.extend(bind(key, action, Some(context), cx));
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
    cx.set_global(KitKeys(kit));
    apply(&ChosenKeys::new(), cx);
}

pub fn apply(chosen: &ChosenKeys, cx: &mut App) {
    let kit = cx.global::<KitKeys>().0.clone();
    let own = bindings(chosen, cx);
    cx.clear_key_bindings();
    cx.bind_keys(kit);
    cx.bind_keys(own);
}
