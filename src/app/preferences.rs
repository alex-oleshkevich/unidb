use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gpui_kit::{App, AppContext as _, Entity, EntityId, Global, SharedString};
use tokio::sync::oneshot;

use super::keys::{self, ChosenKeys, Command};
use super::saves::Saves;
use super::theme;
use crate::history::History;
use crate::local::{Local, State};
use crate::project::Project;
use crate::settings::{Layer, Setting, Settings, Value};

// What the user has set, one for all windows
#[derive(Default)]
pub struct Preferences {
    pub user: Layer,
    pub keys: ChosenKeys,
    pub error: Option<SharedString>,
    // Why nothing of the user is saved, for as long as it is so
    unread: Option<SharedString>,
    // None before the first project is open, and when the file can not be read
    local: Option<Local>,
    queue: Queue,
    pub saves: Saves,
    // Whose settings each running save has, None for the user
    unsaved: Vec<Option<EntityId>>,
}

struct Waiting {
    work: Box<dyn FnOnce() -> Saved + Send>,
    answer: oneshot::Sender<Saved>,
}

// What is not in the files yet, in the order the user has set it
#[derive(Clone, Default)]
pub struct Queue {
    waiting: Arc<Mutex<VecDeque<Waiting>>>,
    writer: Arc<Mutex<()>>,
}

impl Queue {
    // Waits for the save under way and makes those still waiting
    pub fn finish(&self) {
        let _writer = lock(&self.writer);
        loop {
            let next = lock(&self.waiting).pop_front();
            let Some(next) = next else {
                return;
            };
            // The program has quit, and there is no window to say it in
            if let Err(Saved {
                error: Some(error), ..
            }) = next.answer.send((next.work)())
            {
                eprintln!("unidb: {error}");
            }
        }
    }
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Saved {
    error: Option<SharedString>,
    // What the file has now
    user: Option<State>,
    project: Option<Layer>,
}

impl Global for Preferences {}

impl Preferences {
    pub fn local(&self) -> Option<Local> {
        self.local.clone()
    }

    // What the user has set, for what no project has a say in
    pub fn settings(&self) -> Settings {
        Settings {
            user: self.user.clone(),
            project: Layer::default(),
        }
    }
}

pub fn init(cx: &mut App) {
    cx.set_global(Preferences::default());
}

pub fn queue(cx: &App) -> Queue {
    cx.global::<Preferences>().queue.clone()
}

pub fn start(local: Local, state: &State, cx: &mut App) {
    if cx.global::<Preferences>().local.is_some() {
        return;
    }

    let preferences = cx.global_mut::<Preferences>();
    preferences.error = None;
    preferences.unread = None;
    preferences.local = Some(local);
    adopt(state, cx);
}

fn adopt(state: &State, cx: &mut App) {
    let chosen: ChosenKeys = state
        .keys
        .iter()
        .filter_map(|(name, key)| Some((name.clone(), key.as_str()?.to_string())))
        .collect();
    let preferences = cx.global_mut::<Preferences>();
    preferences.user = state.settings.clone();
    if preferences.keys != chosen {
        preferences.keys = chosen.clone();
        keys::apply(&chosen, cx);
    }
}

pub fn fail(error: String, cx: &mut App) {
    let preferences = cx.global_mut::<Preferences>();
    preferences.unread = Some(error.into());
    preferences.error = preferences.unread.clone();
}

pub fn set(setting: Setting, value: Option<Value>, cx: &mut App) {
    cx.global_mut::<Preferences>()
        .user
        .set(setting, value.clone());
    theme::apply_chosen(cx);
    save_user(move |state| state.settings.set(setting, value), cx);
    if setting == Setting::KeepHistory {
        forget_old_history(cx);
    }
}

// None gives the command its own key back
pub fn set_key(command: &'static Command, key: Option<String>, cx: &mut App) {
    let name = command.name.to_string();
    let preferences = cx.global_mut::<Preferences>();
    match key.clone() {
        Some(key) => preferences.keys.insert(name.clone(), key),
        None => preferences.keys.remove(&name),
    };
    let chosen = preferences.keys.clone();
    keys::apply(&chosen, cx);
    save_user(
        move |state| {
            match key {
                Some(key) => state.keys.insert(name, key.into()),
                None => state.keys.remove(&name),
            };
        },
        cx,
    );
}

// The value applies at once; a save that fails brings back what the file has
pub fn set_of_project(
    project: Arc<Mutex<Project>>,
    settings: Entity<Settings>,
    setting: Setting,
    value: Option<Value>,
    cx: &mut App,
) {
    settings.update(cx, |settings, cx| {
        settings.project.set(setting, value.clone());
        cx.notify();
    });

    let work = move || {
        let mut project = lock(&project);
        let saved = project.save_setting(setting, value);

        Saved {
            error: saved.err().map(|error| format!("{error:#}").into()),
            user: None,
            project: Some(project.settings()),
        }
    };
    save(work, Some(settings), cx);
}

// Commands past the new time go now, not at the next look at the history
fn forget_old_history(cx: &mut App) {
    let preferences = cx.global::<Preferences>();
    let Some(local) = preferences.local.clone() else {
        return;
    };

    let queue = preferences.queue.clone();
    cx.background_spawn(async move {
        queue.finish();
        // Of every project; a failure is told at the next use of the history
        History::new(local, "").tidy().ok();
    })
    .detach();
}

fn save_user(change: impl FnOnce(&mut State) + Send + 'static, cx: &mut App) {
    // What kept the file from being read stays on the screen
    let Some(local) = cx.global::<Preferences>().local.clone() else {
        return;
    };

    let work = move || Saved {
        error: local
            .update(change)
            .err()
            .map(|error| format!("{error:#}").into()),
        user: local.read().ok(),
        project: None,
    };
    save(work, None, cx);
}

fn save(
    work: impl FnOnce() -> Saved + Send + 'static,
    settings: Option<Entity<Settings>>,
    cx: &mut App,
) {
    let (answer, saving) = oneshot::channel();
    let preferences = cx.global_mut::<Preferences>();
    preferences.error = preferences.unread.clone();
    let save = preferences.saves.start();
    let queue = preferences.queue.clone();
    let work = Box::new(work);
    lock(&queue.waiting).push_back(Waiting { work, answer });
    let owner = settings.as_ref().map(Entity::entity_id);
    preferences.unsaved.push(owner);

    cx.background_spawn(async move { queue.finish() }).detach();
    cx.spawn(async move |cx| {
        let Ok(saved) = saving.await else {
            return;
        };
        cx.update(|cx| {
            if let Some(error) = saved.error {
                save.fail(error.clone());
                cx.global_mut::<Preferences>().error = Some(error);
            }
            let unsaved = &mut cx.global_mut::<Preferences>().unsaved;
            if let Some(place) = unsaved.iter().position(|other| *other == owner) {
                unsaved.remove(place);
            }
            // A later save has put its value on the screen already
            if unsaved.contains(&owner) {
                return;
            }

            if let Some(state) = saved.user {
                let is_new = cx.global::<Preferences>().user != state.settings;
                adopt(&state, cx);
                if is_new {
                    theme::apply_chosen(cx);
                }
            }
            if let (Some(settings), Some(project)) = (settings, saved.project) {
                settings.update(cx, |settings, cx| {
                    settings.project = project;
                    cx.notify();
                });
            }
        });
    })
    .detach();
}
