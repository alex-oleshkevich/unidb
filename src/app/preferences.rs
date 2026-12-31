use gpui_kit::{App, Global, SharedString, Task};

use super::keys::{self, ChosenKeys, Command};
use super::theme;
use crate::local::{Local, State};
use crate::settings::{Layer, Setting, Value};

// What the user has set, one for all windows
#[derive(Default)]
pub struct Preferences {
    pub user: Layer,
    pub keys: ChosenKeys,
    pub error: Option<SharedString>,
    // None before the first project is open
    local: Option<Local>,
    saving: Option<Task<()>>,
}

impl Global for Preferences {}

impl Preferences {
    pub fn local(&self) -> Option<Local> {
        self.local.clone()
    }
}

pub fn start(local: Local, state: &State, cx: &mut App) {
    if cx.global::<Preferences>().local.is_some() {
        return;
    }

    cx.set_global(Preferences {
        user: state.settings.clone(),
        keys: state.keys.clone(),
        local: Some(local),
        ..Preferences::default()
    });
    keys::apply(&state.keys, cx);
}

pub fn set(setting: Setting, value: Option<Value>, cx: &mut App) {
    cx.global_mut::<Preferences>()
        .user
        .set(setting, value.clone());
    theme::apply_chosen(cx);
    save(move |state| state.settings.set(setting, value), cx);
}

// None gives the command its own key back
pub fn set_key(command: &'static Command, key: Option<String>, cx: &mut App) {
    let change = move |keys: &mut ChosenKeys| match key {
        Some(key) => keys.insert(command.name.to_string(), key),
        None => keys.remove(command.name),
    };
    let preferences = cx.global_mut::<Preferences>();
    change.clone()(&mut preferences.keys);
    let chosen = preferences.keys.clone();
    keys::apply(&chosen, cx);
    save(
        move |state| {
            change(&mut state.keys);
        },
        cx,
    );
}

fn save(change: impl FnOnce(&mut State) + Send + 'static, cx: &mut App) {
    let preferences = cx.global_mut::<Preferences>();
    preferences.error = None;
    let before = preferences.saving.take();
    let Some(local) = preferences.local.clone() else {
        return;
    };

    let work = cx.background_executor().spawn(async move {
        // Two saves of one setting land in the order the user made them
        if let Some(before) = before {
            before.await;
        }
        local.update(change)
    });
    let saving = cx.spawn(async move |cx| {
        if let Err(error) = work.await {
            cx.update(|cx| {
                cx.global_mut::<Preferences>().error = Some(format!("{error:#}").into());
            });
        }
    });
    cx.global_mut::<Preferences>().saving = Some(saving);
}
