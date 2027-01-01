use std::collections::BTreeMap;

use crate::visible::visible;
use gpui_kit::SharedString;
use tokio::sync::watch;

#[derive(Default)]
struct State {
    under_way: BTreeMap<u64, SharedString>,
    started: u64,
    failures: usize,
    failure: Option<SharedString>,
}

// The saves on their way to the files: a window closes only after them
#[derive(Clone, Default)]
pub struct Saves(watch::Sender<State>);

// Lasts until the window has shown how the save ended
pub struct Save {
    saves: Saves,
    save_id: u64,
}

// Each waiter learns of the failures since it began to wait
pub struct Waiter {
    saves: Saves,
    failures: usize,
}

impl Saves {
    // The name is for the user who waits for it
    pub fn start(&self, name: impl Into<SharedString>) -> Save {
        let mut save_id = 0;
        self.0.send_modify(|state| {
            state.started += 1;
            save_id = state.started;
            state.under_way.insert(save_id, name.into());
        });

        Save {
            saves: self.clone(),
            save_id,
        }
    }

    pub fn names(&self) -> Vec<SharedString> {
        let mut names = Vec::new();
        for name in self.0.borrow().under_way.values() {
            let name = SharedString::from(visible(name));
            if !names.contains(&name) {
                names.push(name);
            }
        }

        names
    }

    pub fn wait(&self) -> Waiter {
        Waiter {
            saves: self.clone(),
            failures: self.0.borrow().failures,
        }
    }
}

impl Waiter {
    pub fn has_landed(&self) -> bool {
        self.saves.0.borrow().under_way.is_empty()
    }

    pub async fn landed(&self) {
        let mut state = self.saves.0.subscribe();
        state
            .wait_for(|state| state.under_way.is_empty())
            .await
            .ok();
    }

    pub fn failure(&self) -> Option<SharedString> {
        let state = self.saves.0.borrow();
        if state.failures == self.failures {
            return None;
        }

        state.failure.clone()
    }
}

impl Save {
    pub fn fail(&self, error: impl Into<SharedString>) {
        self.saves.0.send_modify(|state| {
            state.failures += 1;
            state.failure = Some(error.into());
        });
    }
}

impl Drop for Save {
    fn drop(&mut self) {
        self.saves.0.send_modify(|state| {
            state.under_way.remove(&self.save_id);
        });
    }
}
