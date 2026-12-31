use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const MAX_TEXT_CHARS: usize = 200;
pub const MAX_KEEP_DAYS: u32 = 3_650;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    General,
    Appearance,
    Editor,
    Tables,
    Queries,
    Keys,
    Passwords,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    AtStart,
    RestoreTabs,
    ExportFolder,
    CheckUpdates,
    Theme,
    UiFont,
    UiSize,
    CodeFont,
    CodeSize,
    TableRows,
    RowCounts,
    Run,
    CompleteWhileTyping,
    TabSize,
    WrapLines,
    PageRows,
    LongValues,
    FormatDocuments,
    NullText,
    Dates,
    ThousandsSeparator,
    RowLimit,
    PausedResult,
    StatementTimeout,
    KeepHistory,
    ProductionSql,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Switch(bool),
    Number(u32),
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Switch(bool),
    // Stored names with their labels; the first one is the default
    Choice(&'static [(&'static str, &'static str)]),
    Number {
        default: u32,
        min: u32,
        max: u32,
        unit: &'static str,
    },
    Text(&'static str),
    // Empty for the first installed font of the program's own list
    Font,
    // Empty for the Downloads folder
    Folder,
}

pub struct Spec {
    pub setting: Setting,
    pub page: Page,
    pub name: &'static str,
    pub label: &'static str,
    pub control: Control,
}

const fn spec(
    setting: Setting,
    page: Page,
    name: &'static str,
    label: &'static str,
    control: Control,
) -> Spec {
    Spec {
        setting,
        page,
        name,
        label,
        control,
    }
}

const fn number(default: u32, min: u32, max: u32, unit: &'static str) -> Control {
    Control::Number {
        default,
        min,
        max,
        unit,
    }
}

// In the order of Setting, which is the order on the screen
pub static SPECS: [Spec; 26] = [
    spec(
        Setting::AtStart,
        Page::General,
        "at_start",
        "At start",
        Control::Choice(&[("last", "Last project"), ("empty", "Empty")]),
    ),
    spec(
        Setting::RestoreTabs,
        Page::General,
        "restore_tabs",
        "Restore tabs",
        Control::Switch(true),
    ),
    spec(
        Setting::ExportFolder,
        Page::General,
        "export_folder",
        "Save exports to",
        Control::Folder,
    ),
    spec(
        Setting::CheckUpdates,
        Page::General,
        "check_updates",
        "Check for updates",
        Control::Switch(true),
    ),
    spec(
        Setting::Theme,
        Page::Appearance,
        "theme",
        "Theme",
        Control::Choice(&[("system", "System"), ("light", "Light"), ("dark", "Dark")]),
    ),
    spec(
        Setting::UiFont,
        Page::Appearance,
        "ui_font",
        "Interface font",
        Control::Font,
    ),
    spec(
        Setting::UiSize,
        Page::Appearance,
        "ui_size",
        "Interface size",
        number(14, 11, 20, "px"),
    ),
    spec(
        Setting::CodeFont,
        Page::Appearance,
        "code_font",
        "Code font",
        Control::Font,
    ),
    spec(
        Setting::CodeSize,
        Page::Appearance,
        "code_size",
        "Code size",
        number(13, 10, 24, "px"),
    ),
    spec(
        Setting::TableRows,
        Page::Appearance,
        "table_rows",
        "Table rows",
        Control::Choice(&[("compact", "Compact"), ("normal", "Normal")]),
    ),
    spec(
        Setting::RowCounts,
        Page::Appearance,
        "row_counts",
        "Counts in the tree",
        Control::Switch(true),
    ),
    spec(
        Setting::Run,
        Page::Editor,
        "run",
        "Run",
        Control::Choice(&[("statement", "Statement"), ("file", "File")]),
    ),
    spec(
        Setting::CompleteWhileTyping,
        Page::Editor,
        "complete_while_typing",
        "Complete while typing",
        Control::Switch(true),
    ),
    spec(
        Setting::TabSize,
        Page::Editor,
        "tab_size",
        "Tab size",
        number(2, 1, 8, "spaces"),
    ),
    spec(
        Setting::WrapLines,
        Page::Editor,
        "wrap_lines",
        "Wrap lines",
        Control::Switch(false),
    ),
    spec(
        Setting::PageRows,
        Page::Tables,
        "page_rows",
        "Rows per page",
        number(500, 10, 10_000, "rows"),
    ),
    spec(
        Setting::LongValues,
        Page::Tables,
        "long_values",
        "Open long values in",
        Control::Choice(&[("panel", "Panel"), ("dialog", "Dialog")]),
    ),
    spec(
        Setting::FormatDocuments,
        Page::Tables,
        "format_documents",
        "Format JSON and XML when opened",
        Control::Switch(true),
    ),
    spec(
        Setting::NullText,
        Page::Tables,
        "null_text",
        "NULL shown as",
        Control::Text("NULL"),
    ),
    spec(
        Setting::Dates,
        Page::Tables,
        "dates",
        "Dates",
        Control::Choice(&[("server", "Server"), ("local", "Local time")]),
    ),
    spec(
        Setting::ThousandsSeparator,
        Page::Tables,
        "thousands_separator",
        "Thousands separator",
        Control::Switch(false),
    ),
    spec(
        Setting::RowLimit,
        Page::Queries,
        "row_limit",
        "Row limit",
        number(1_000, 10, 100_000, "rows"),
    ),
    spec(
        Setting::PausedResult,
        Page::Queries,
        "paused_result",
        "Close a paused result after",
        number(30, 1, 3_600, "s"),
    ),
    spec(
        Setting::StatementTimeout,
        Page::Queries,
        "statement_timeout",
        "Statement timeout, 0 for none",
        number(0, 0, 86_400, "s"),
    ),
    spec(
        Setting::KeepHistory,
        Page::Queries,
        "keep_history",
        "Keep history",
        number(30, 1, MAX_KEEP_DAYS, "days"),
    ),
    spec(
        Setting::ProductionSql,
        Page::Queries,
        "production_sql",
        "SQL text in history on production",
        Control::Switch(false),
    ),
];

impl Setting {
    pub fn spec(self) -> &'static Spec {
        &SPECS[self as usize]
    }

    // How the program looks and starts is a matter of this computer. A project comes from git: it
    // can not make Run send more than the statement, lift a time limit, give NULL another look, or
    // decide which SQL is written down here
    pub fn is_for_project(self) -> bool {
        let is_users_alone = matches!(
            self,
            Self::Run
                | Self::StatementTimeout
                | Self::PausedResult
                | Self::NullText
                | Self::KeepHistory
                | Self::ProductionSql
        );

        !is_users_alone
            && matches!(
                self.spec().page,
                Page::Editor | Page::Tables | Page::Queries
            )
    }

    // Rows take memory, so a project may ask for fewer than the user does, never for more
    pub fn is_users_most(self) -> bool {
        matches!(self, Self::RowLimit | Self::PageRows)
    }

    fn default(self) -> Value {
        match self.spec().control {
            Control::Switch(on) => Value::Switch(on),
            Control::Choice(choices) => Value::Text(choices[0].0.to_string()),
            Control::Number { default, .. } => Value::Number(default),
            Control::Text(text) => Value::Text(text.to_string()),
            Control::Font | Control::Folder => Value::Text(String::new()),
        }
    }

    pub fn accepts(self, value: &Value) -> bool {
        match (self.spec().control, value) {
            (Control::Switch(_), Value::Switch(_)) => true,
            (Control::Number { min, max, .. }, Value::Number(number)) => {
                (min..=max).contains(number)
            }
            (Control::Choice(choices), Value::Text(text)) => {
                choices.iter().any(|(name, _)| name == text)
            }
            // Nothing in place of NULL would look like an empty text
            (Control::Text(_), Value::Text(text)) => !text.trim().is_empty() && is_short_line(text),
            (Control::Font, Value::Text(text)) => is_short_line(text),
            (Control::Folder, Value::Text(text)) => {
                text.is_empty() || (folder(text).is_some() && !text.contains(char::is_control))
            }
            _ => false,
        }
    }
}

// "~/" is the home folder. None for a path that depends on where the program was started
pub fn folder(text: &str) -> Option<PathBuf> {
    let path = match text.strip_prefix("~/") {
        Some(rest) => std::env::home_dir()?.join(rest),
        None => PathBuf::from(text),
    };

    path.is_absolute().then_some(path)
}

fn is_short_line(text: &str) -> bool {
    text.chars().count() <= MAX_TEXT_CHARS && !text.contains(char::is_control)
}

// The values one file gives. Names of a newer version stay in it
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Layer(BTreeMap<String, serde_json::Value>);

impl Layer {
    pub fn get(&self, setting: Setting) -> Option<Value> {
        let value = self.0.get(setting.spec().name)?;

        serde_json::from_value(value.clone())
            .ok()
            .filter(|value| setting.accepts(value))
    }

    pub fn set(&mut self, setting: Setting, value: Option<Value>) {
        let name = setting.spec().name.to_string();
        match value.and_then(|value| serde_json::to_value(value).ok()) {
            Some(value) => self.0.insert(name, value),
            None => self.0.remove(&name),
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Default,
    User,
    Project,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub user: Layer,
    pub project: Layer,
}

impl Settings {
    pub fn find(&self, setting: Setting) -> (Value, Origin) {
        let project = setting
            .is_for_project()
            .then(|| self.project.get(setting))
            .flatten()
            .filter(|value| self.may_replace(setting, value));
        if let Some(value) = project {
            return (value, Origin::Project);
        }

        self.own(setting)
    }

    // Without the project
    pub fn own(&self, setting: Setting) -> (Value, Origin) {
        match self.user.get(setting) {
            Some(value) => (value, Origin::User),
            None => (setting.default(), Origin::Default),
        }
    }

    pub fn may_replace(&self, setting: Setting, value: &Value) -> bool {
        match (value, self.own(setting).0) {
            (Value::Number(number), Value::Number(own)) if setting.is_users_most() => {
                *number <= own
            }
            _ => true,
        }
    }

    pub fn is_on(&self, setting: Setting) -> bool {
        self.find(setting).0 == Value::Switch(true)
    }

    pub fn number(&self, setting: Setting) -> u32 {
        match self.find(setting).0 {
            Value::Number(number) => number,
            Value::Switch(_) | Value::Text(_) => 0,
        }
    }

    // None for 0
    pub fn seconds(&self, setting: Setting) -> Option<Duration> {
        let seconds = self.number(setting);

        (seconds > 0).then(|| Duration::from_secs(seconds.into()))
    }

    pub fn text(&self, setting: Setting) -> String {
        match self.find(setting).0 {
            Value::Text(text) => text,
            Value::Switch(_) | Value::Number(_) => String::new(),
        }
    }
}

pub fn search(text: &str) -> Vec<&'static Spec> {
    SPECS
        .iter()
        .filter(|spec| matches(spec.label, text))
        .collect()
}

// Every word of the search is in the label
pub fn matches(label: &str, text: &str) -> bool {
    let label = label.to_lowercase();

    text.to_lowercase()
        .split_whitespace()
        .all(|word| label.contains(word))
}
