use std::future::Future;

use gpui_kit::SharedString;
use tokio::sync::watch;

#[derive(Default)]
struct State {
    under_way: usize,
    failure: Option<SharedString>,
}

// The saves on their way to the files: a window closes only after them
#[derive(Clone, Default)]
pub struct Saves(watch::Sender<State>);

// Lasts until the window has shown how the save ended
pub struct Save(Saves);

impl Saves {
    pub fn start(&self) -> Save {
        self.0.send_modify(|state| state.under_way += 1);

        Save(self.clone())
    }

    // None when nothing is on its way; the answer is what has failed in the meantime
    pub fn landed(&self) -> Option<impl Future<Output = Option<SharedString>> + use<>> {
        if self.0.borrow().under_way == 0 {
            return None;
        }

        self.0.send_modify(|state| state.failure = None);
        let mut state = self.0.subscribe();
        Some(async move {
            let landed = state.wait_for(|state| state.under_way == 0).await;
            landed.ok().and_then(|state| state.failure.clone())
        })
    }
}

impl Save {
    pub fn fail(&self, error: impl Into<SharedString>) {
        self.0
            .0
            .send_modify(|state| state.failure = Some(error.into()));
    }
}

impl Drop for Save {
    fn drop(&mut self) {
        self.0.0.send_modify(|state| state.under_way -= 1);
    }
}
