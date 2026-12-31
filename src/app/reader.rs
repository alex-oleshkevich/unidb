use std::rc::Rc;

use gpui_kit::Task;
use tokio::sync::futures::Notified;
use tokio::sync::{Mutex, Notify};

use super::Runtime;
use super::query_tab::open;
use crate::db::{Access, DbError, Limits, Session};
use crate::project::Connection;
use crate::secrets::Login;

// What an answer, or none, says about the server
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    Answer,
    // It is there, but ended the session or refused a new one
    Refusal,
    Silence,
    // The statement was stopped here, so neither
    Nothing,
}

impl Heard {
    pub fn of(error: &DbError) -> Self {
        if error.timed_out {
            Self::Nothing
        // The tab says itself that the login was refused
        } else if !error.connection_lost || error.is_login_refused() {
            Self::Answer
        } else if error.code.is_some() {
            Self::Refusal
        } else {
            Self::Silence
        }
    }
}

// The tree and the table tabs of a connection read through one session
#[derive(Clone, Default)]
pub struct SharedReader {
    slot: Rc<Mutex<Option<Rc<Session>>>>,
    gone: Rc<Notify>,
}

impl SharedReader {
    pub fn is(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.slot, &other.slot)
    }

    pub async fn session(
        &self,
        runtime: Runtime,
        connection: Connection,
        login: Login,
    ) -> Result<Rc<Session>, DbError> {
        // Held while connecting, so that a second caller waits for the same session
        let mut shared = self.slot.lock().await;
        if let Some(session) = &*shared {
            return Ok(session.clone());
        }

        // The tree and the tables only read, whatever the connection allows
        let session = open(runtime, connection, login, Access::ReadOnly, None).await?;

        Ok(shared.insert(Rc::new(session)).clone())
    }

    // Drops a session that never answers; true when one is left, though it may be closed
    pub async fn drop_silent(&self, patience: impl FnOnce() -> Task<()>) -> bool {
        let Some(session) = self.slot.lock().await.clone() else {
            return false;
        };

        let mut run = session.run_page("select 1", Limits::of(1).closed());
        let answer = async { while run.next().await.is_some() {} };
        tokio::select! {
            biased;
            () = answer => true,
            () = patience() => {
                self.forget(&session).await;
                false
            }
        }
    }

    // A session that ended while nobody used it is opened again by the next read
    pub async fn drop_dead(&self) {
        let Some(session) = self.slot.lock().await.clone() else {
            return;
        };

        tokio::select! {
            is_alive = session.is_alive() => {
                if !is_alive {
                    self.forget(&session).await;
                }
            }
            () = self.given_up() => {}
        }
    }

    // Reads that wait on a session of a server that is away would wait for ever
    pub fn give_up(&self) {
        self.gone.notify_waiters();
    }

    pub fn given_up(&self) -> Notified<'_> {
        self.gone.notified()
    }

    // Another caller may have connected again already
    pub async fn forget(&self, lost: &Rc<Session>) {
        self.slot
            .lock()
            .await
            .take_if(|session| Rc::ptr_eq(session, lost));
    }
}
