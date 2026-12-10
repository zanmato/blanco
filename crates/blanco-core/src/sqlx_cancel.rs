//! Cancelling a statement on the server when its run is dropped, for the
//! drivers built on sqlx. Stop and the query timeout drop a run's future, and
//! sqlx would hand the connection back to the pool only by waiting for the
//! statement to end, leaving it running on the server and the pool's
//! connection busy behind it.

use std::sync::{Arc, Mutex, PoisonError};

use sqlx::pool::PoolConnection;
use sqlx::{Connection, Database, Executor};

/// The id the server gave a pool's connection, recorded when it connects
/// (`Dialect::own_session_id_query`). Only meaningful for a pool of one
/// connection, where the id the last connection recorded is the id of the
/// connection a run acquires.
#[derive(Clone, Default)]
pub struct SessionId(Arc<Mutex<Option<String>>>);

impl SessionId {
    pub fn set(&self, id: Option<String>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = id;
    }

    fn current(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A statement running on a pool's connection. Dropped while still armed,
/// it sends `Dialect::cancel_query_statement` for the connection's session
/// from a connection of its own and closes the busy one. A run disarms it
/// once the server has answered, with rows or with an error.
pub struct RunningStatement<DB>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    pub connection: PoolConnection<DB>,
    pub cancel: CancelOnDrop<DB>,
}

impl<DB> RunningStatement<DB>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    pub async fn start(
        pool: &sqlx::Pool<DB>,
        session: &SessionId,
        database_type: crate::DatabaseType,
    ) -> Result<Self, sqlx::Error> {
        let connection = pool.acquire().await?;
        let request = session.current().and_then(|id| {
            Some(CancelRequest {
                statement: database_type.dialect().cancel_query_statement(&id)?,
                options: pool.connect_options(),
            })
        });
        Ok(Self {
            connection,
            cancel: CancelOnDrop(request),
        })
    }
}

impl<DB> Drop for RunningStatement<DB>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    fn drop(&mut self) {
        let Some(request) = self.cancel.0.take() else {
            return;
        };
        // The connection may still be reading the statement's reply. Closing
        // it rather than reusing it also keeps a cancel that arrives late
        // from stopping the next run's statement.
        self.connection.close_on_drop();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(request.send());
            }
            Err(error) => tracing::warn!("Could not cancel a dropped statement: {error}"),
        }
    }
}

pub struct CancelOnDrop<DB: Database>(Option<CancelRequest<DB>>);

impl<DB: Database> CancelOnDrop<DB> {
    /// The server has answered, so dropping the statement cancels nothing.
    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

struct CancelRequest<DB: Database> {
    statement: String,
    options: Arc<<DB::Connection as Connection>::Options>,
}

impl<DB> CancelRequest<DB>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    async fn send(self) {
        let cancel = async {
            let mut connection = DB::Connection::connect_with(&self.options).await?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(self.statement))
                .execute(&mut connection)
                .await?;
            connection.close().await
        };
        match tokio::time::timeout(crate::connect_timeout(), cancel).await {
            Ok(Ok(())) => tracing::debug!("Cancelled a dropped statement"),
            Ok(Err(error)) => tracing::warn!("Could not cancel a dropped statement: {error}"),
            Err(_) => tracing::warn!("Cancelling a dropped statement timed out"),
        }
    }
}
