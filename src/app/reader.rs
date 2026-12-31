use std::rc::Rc;

use gpui_kit::Task;
use tokio::sync::Mutex;

use super::Runtime;
use super::query_tab::open;
use crate::db::{Access, DbError, Session};
use crate::project::Connection;
use crate::secrets::Login;

// The tree and the table tabs of a connection read through one session
#[derive(Clone, Default)]
pub struct SharedReader(Rc<Mutex<Option<Rc<Session>>>>);

impl SharedReader {
    pub fn is(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub async fn session(
        &self,
        runtime: Runtime,
        connection: Connection,
        login: Login,
    ) -> Result<Rc<Session>, DbError> {
        // Held while connecting, so that a second caller waits for the same session
        let mut shared = self.0.lock().await;
        if let Some(session) = &*shared {
            return Ok(session.clone());
        }

        // The tree and the tables only read, whatever the connection allows
        let session = open(runtime, connection, login, Access::ReadOnly, None).await?;

        Ok(shared.insert(Rc::new(session)).clone())
    }

    // A server that went away without a word leaves a session that never answers
    pub async fn drop_silent(&self, patience: Task<()>) {
        let Some(session) = self.0.lock().await.clone() else {
            return;
        };

        let mut run = session.run_closed("select 1", 1);
        let answer = async { while run.next().await.is_some() {} };
        tokio::select! {
            biased;
            () = answer => {}
            () = patience => self.forget(&session).await,
        }
    }

    // Another caller may have connected again already
    pub async fn forget(&self, lost: &Rc<Session>) {
        self.0
            .lock()
            .await
            .take_if(|session| Rc::ptr_eq(session, lost));
    }
}
