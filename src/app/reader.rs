use std::rc::Rc;

use tokio::runtime::Handle;
use tokio::sync::Mutex;

use super::query_tab::open;
use crate::db::{Access, DbError, Password, Session};
use crate::project::Connection;

// The tree and the table tabs of a connection read through one session
#[derive(Clone, Default)]
pub struct SharedReader(Rc<Mutex<Option<Rc<Session>>>>);

impl SharedReader {
    pub fn is(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub async fn session(
        &self,
        runtime: Handle,
        connection: Connection,
        password: Option<Password>,
    ) -> Result<Rc<Session>, DbError> {
        // Held while connecting, so that a second caller waits for the same session
        let mut shared = self.0.lock().await;
        if let Some(session) = &*shared {
            return Ok(session.clone());
        }

        // The tree and the tables only read, whatever the connection allows
        let session = open(runtime, connection, password, Access::ReadOnly, None).await?;

        Ok(shared.insert(Rc::new(session)).clone())
    }

    // Another caller may have connected again already
    pub async fn forget(&self, lost: &Rc<Session>) {
        self.0
            .lock()
            .await
            .take_if(|session| Rc::ptr_eq(session, lost));
    }
}
