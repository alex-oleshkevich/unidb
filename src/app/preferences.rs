use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use gpui_kit::{App, AppContext as _, Entity, EntityId, Global, SharedString};
use tokio::sync::oneshot;

use super::keys::{self, ChosenKeys, Command};
use super::saves::Saves;
use super::{settings_window, theme, windows};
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
    // Of the user alone: those of a project belong to its window
    pub saves: Saves,
    // Whose settings each running save has, None for the user
    unsaved: Vec<Option<EntityId>>,
}

struct Waiting {
    work: Box<dyn FnOnce() -> Saved + Send>,
    answer: oneshot::Sender<Saved>,
}

#[derive(Default)]
struct Lane {
    waiting: VecDeque<Waiting>,
    is_busy: bool,
}

#[derive(Default)]
struct Lanes {
    // One file each, None for the user's: a file that does not answer holds back no other
    of: HashMap<Option<EntityId>, Lane>,
    has_quit: bool,
}

// What is not in the files yet, in the order the user has set it
#[derive(Clone, Default)]
pub struct Queue(Arc<(Mutex<Lanes>, Condvar)>);

impl Queue {
    fn push(&self, owner: Option<EntityId>, waiting: Waiting) {
        let (lanes, _) = &*self.0;
        let mut lanes = lock(lanes);
        lanes
            .of
            .entry(owner)
            .or_default()
            .waiting
            .push_back(waiting);
    }

    // Leaves at once when another writer is at the lane, which takes the new work too
    fn write(&self, owner: Option<EntityId>) {
        let (lanes, changed) = &*self.0;
        loop {
            let next = {
                let mut lanes = lock(lanes);
                let Some(lane) = lanes.of.get_mut(&owner).filter(|lane| !lane.is_busy) else {
                    return;
                };
                let Some(next) = lane.waiting.pop_front() else {
                    lanes.of.remove(&owner);
                    changed.notify_all();
                    return;
                };
                lane.is_busy = true;
                next
            };

            let saved = catch_unwind(AssertUnwindSafe(next.work)).unwrap_or_else(|_| Saved {
                error: Some("the settings are not saved".into()),
                user: None,
                project: None,
            });
            let mut lanes = lock(lanes);
            // There is no window to say it in
            if let (true, Some(error)) = (lanes.has_quit, &saved.error) {
                eprintln!("unidb: {error}");
            }
            if let Some(lane) = lanes.of.get_mut(&owner) {
                lane.is_busy = false;
            }
            changed.notify_all();
            drop(lanes);
            next.answer.send(saved).ok();
        }
    }

    // The program quits: makes the saves still waiting, and waits for those under way
    pub fn finish(&self) {
        let (shared, changed) = &*self.0;
        let mut lanes = lock(shared);
        lanes.has_quit = true;
        while !lanes.of.is_empty() {
            let idle = lanes.of.iter().find(|(_, lane)| !lane.is_busy);
            if let Some(owner) = idle.map(|(owner, _)| *owner) {
                drop(lanes);
                self.write(owner);
                lanes = lock(shared);
            } else {
                lanes = changed.wait(lanes).unwrap_or_else(PoisonError::into_inner);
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
    // macOS ends the process inside its own quit, and only this runs there
    cx.on_app_quit(|cx| {
        settings_window::save_fields(cx);
        let queue = queue(cx);
        cx.background_spawn(async move { queue.finish() })
    })
    .detach();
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
    saves: &Saves,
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
    save(work, Some(settings), saves, cx);
}

// Commands past the new time go now, not at the next look at the history
fn forget_old_history(cx: &mut App) {
    let Some(local) = cx.global::<Preferences>().local.clone() else {
        return;
    };

    let work = move || {
        // Of every project; a failure is told at the next use of the history
        History::new(local.clone(), "").tidy().ok();

        Saved {
            error: None,
            user: local.read().ok(),
            project: None,
        }
    };
    let saves = cx.global::<Preferences>().saves.clone();
    save(work, None, &saves, cx);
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
    let saves = cx.global::<Preferences>().saves.clone();
    save(work, None, &saves, cx);
}

fn save(
    work: impl FnOnce() -> Saved + Send + 'static,
    settings: Option<Entity<Settings>>,
    saves: &Saves,
    cx: &mut App,
) {
    let (answer, saving) = oneshot::channel();
    let preferences = cx.global_mut::<Preferences>();
    preferences.error = preferences.unread.clone();
    let save = saves.start("settings");
    let queue = preferences.queue.clone();
    let work = Box::new(work);
    let owner = settings.as_ref().map(Entity::entity_id);
    queue.push(owner, Waiting { work, answer });
    preferences.unsaved.push(owner);

    cx.background_spawn(async move { queue.write(owner) })
        .detach();
    cx.spawn(async move |cx| {
        let Ok(saved) = saving.await else {
            return;
        };
        cx.update(|cx| {
            if let Some(error) = saved.error {
                save.fail(error.clone());
                if !settings_window::is_open(cx) {
                    windows::show_error(&error, settings.as_ref(), cx);
                }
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
