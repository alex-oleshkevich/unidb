use gpui_kit::{App, Global, SharedString, Task};

use super::theme;
use crate::local::Local;
use crate::settings::{Layer, Setting, Value};

// What the user has set, one for all windows
#[derive(Default)]
pub struct Preferences {
    pub user: Layer,
    pub error: Option<SharedString>,
    // None before the first project is open
    local: Option<Local>,
    saving: Option<Task<()>>,
}

impl Global for Preferences {}

pub fn start(local: Local, user: Layer, cx: &mut App) {
    if cx.global::<Preferences>().local.is_some() {
        return;
    }

    cx.set_global(Preferences {
        user,
        local: Some(local),
        ..Preferences::default()
    });
}

pub fn set(setting: Setting, value: Option<Value>, cx: &mut App) {
    let preferences = cx.global_mut::<Preferences>();
    preferences.user.set(setting, value.clone());
    preferences.error = None;
    let before = preferences.saving.take();
    let local = preferences.local.clone();
    theme::apply_chosen(cx);

    let Some(local) = local else {
        return;
    };
    let work = cx.background_executor().spawn(async move {
        // Two saves of one setting land in the order the user made them
        if let Some(before) = before {
            before.await;
        }
        local.update(|state| state.settings.set(setting, value))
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
