//! The connection pool of the store. A query whose caller stopped waiting (a
//! time limit, a client that left) goes on in PostgreSQL, and `deadpool` would
//! hand its busy connection to the next caller. Such a connection only comes
//! back once it is idle; a query that takes longer is cancelled.

use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use deadpool_postgres::{ClientWrapper, Object, Pool, PoolError, Transaction, TransactionBuilder};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Error as PgError, IsolationLevel, Row, ToStatement};

use crate::dsn::{ParsedDsn, cancel_query};
use crate::error::Error;

/// An ordinary answer or rollback arrives within this; what takes longer is
/// cancelled, as nobody waits for it any more.
const ANSWER_GRACE: Duration = Duration::from_millis(100);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// Each cancellation opens a connection of its own; this many are sent at once.
/// An abandoned connection keeps its place in the pool until its query ended.
/// Only if the cancellation fails is it replaced earlier: PostgreSQL then keeps
/// the old query and its locks until it notices that the connection is closed.
const MAX_CANCELS: usize = 4;

struct Canceller {
    dsn: Arc<ParsedDsn>,
    turns: Semaphore,
}

impl Canceller {
    async fn cancel(&self, object: &Object) -> Result<(), Error> {
        let _turn = self.turns.acquire().await;
        cancel_query(&self.dsn, object).await
    }
}

/// Pool whose connections are idle whenever they are handed out.
pub struct DbPool {
    pub(crate) inner: Pool,
    canceller: Arc<Canceller>,
}

impl DbPool {
    pub(crate) fn new(inner: Pool, dsn: Arc<ParsedDsn>) -> Self {
        let turns = Semaphore::new(MAX_CANCELS);
        Self {
            inner,
            canceller: Arc::new(Canceller { dsn, turns }),
        }
    }

    pub async fn get(&self) -> Result<DbConn, PoolError> {
        Ok(DbConn {
            object: Some(self.inner.get().await?),
            unanswered: AtomicUsize::new(0),
            canceller: Arc::clone(&self.canceller),
        })
    }
}

/// A connection of [`DbPool`]. The methods of this type know when their answer
/// is complete; after any other one, reached by dereferencing, the connection
/// is checked before it goes back.
///
/// Never send `BEGIN` as a statement: it counts as answered, and the open
/// transaction would go back to the pool. Use [`Self::transaction`].
pub struct DbConn {
    /// Present until dropped.
    object: Option<Object>,
    unanswered: AtomicUsize,
    canceller: Arc<Canceller>,
}

type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

impl DbConn {
    /// For [`Self::answered`]; nothing else counts what is sent on it.
    pub(crate) fn object(&self) -> &Object {
        self.object.as_ref().expect("present until dropped")
    }

    /// If `answer` is dropped half way, the count stays up.
    pub(crate) async fn answered<T>(&self, answer: impl Future<Output = T>) -> T {
        self.unanswered.fetch_add(1, Ordering::Relaxed);
        let result = answer.await;
        self.unanswered.fetch_sub(1, Ordering::Relaxed);
        result
    }

    pub async fn query<T>(&self, statement: &T, params: Params<'_>) -> Result<Vec<Row>, PgError>
    where
        T: ?Sized + ToStatement + Sync,
    {
        self.answered(self.object().query(statement, params)).await
    }

    pub async fn query_one<T>(&self, statement: &T, params: Params<'_>) -> Result<Row, PgError>
    where
        T: ?Sized + ToStatement + Sync,
    {
        self.answered(self.object().query_one(statement, params))
            .await
    }

    pub async fn query_opt<T>(
        &self,
        statement: &T,
        params: Params<'_>,
    ) -> Result<Option<Row>, PgError>
    where
        T: ?Sized + ToStatement + Sync,
    {
        self.answered(self.object().query_opt(statement, params))
            .await
    }

    pub async fn execute<T>(&self, statement: &T, params: Params<'_>) -> Result<u64, PgError>
    where
        T: ?Sized + ToStatement + Sync,
    {
        self.answered(self.object().execute(statement, params))
            .await
    }

    pub async fn batch_execute(&self, sql: &str) -> Result<(), PgError> {
        self.answered(self.object().batch_execute(sql)).await
    }

    /// Counts as unanswered until its commit or rollback was answered.
    pub async fn transaction(&mut self) -> Result<DbTransaction<'_>, PgError> {
        self.build_transaction().start().await
    }

    pub fn build_transaction(&mut self) -> DbTransactionBuilder<'_> {
        let object = self.object.as_mut().expect("present until dropped");
        DbTransactionBuilder {
            inner: object.build_transaction(),
            unanswered: &self.unanswered,
        }
    }
}

pub struct DbTransactionBuilder<'a> {
    inner: TransactionBuilder<'a>,
    unanswered: &'a AtomicUsize,
}

impl<'a> DbTransactionBuilder<'a> {
    #[must_use]
    pub fn isolation_level(mut self, level: IsolationLevel) -> Self {
        self.inner = self.inner.isolation_level(level);
        self
    }

    #[must_use]
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.inner = self.inner.read_only(read_only);
        self
    }

    pub async fn start(self) -> Result<DbTransaction<'a>, PgError> {
        self.unanswered.fetch_add(1, Ordering::Relaxed);
        match self.inner.start().await {
            Ok(inner) => Ok(DbTransaction {
                inner,
                unanswered: self.unanswered,
            }),
            Err(err) => {
                self.unanswered.fetch_sub(1, Ordering::Relaxed);
                Err(err)
            }
        }
    }
}

impl Deref for DbConn {
    type Target = ClientWrapper;

    fn deref(&self) -> &ClientWrapper {
        self.unanswered.fetch_add(1, Ordering::Relaxed);
        self.object()
    }
}

impl DerefMut for DbConn {
    fn deref_mut(&mut self) -> &mut ClientWrapper {
        self.unanswered.fetch_add(1, Ordering::Relaxed);
        self.object.as_mut().expect("present until dropped")
    }
}

impl Drop for DbConn {
    fn drop(&mut self) {
        let Some(object) = self.object.take() else {
            return;
        };
        if *self.unanswered.get_mut() == 0 {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(settle(object, Arc::clone(&self.canceller)));
            }
            Err(_) => drop(Object::take(object)),
        }
    }
}

/// Keeps `object` out of the pool until everything sent on it was answered.
/// Nobody waits for this task, a shutdown just drops it.
async fn settle(object: Object, canceller: Arc<Canceller>) {
    {
        // Answered after all that was sent before, a rollback included.
        let last = object.batch_execute("");
        tokio::pin!(last);
        if let Ok(answer) = timeout(ANSWER_GRACE, &mut last).await {
            if answer.is_ok() {
                return;
            }
        } else {
            let ended = timeout(CANCEL_TIMEOUT, async {
                canceller.cancel(&object).await?;
                // The cancellation may hit this statement too, that is fine.
                let _ = last.await;
                Ok::<_, Error>(())
            })
            .await;
            match ended {
                Ok(Ok(())) => tracing::debug!("cancelled a database query nobody waits for"),
                Ok(Err(err)) => tracing::warn!(error = %err, "cancelling a database query failed"),
                Err(_) => tracing::warn!("a cancelled database query did not end in time"),
            }
        }
    }
    // Never used again: the cancellation could arrive late and hit the next
    // query. Closing also ends a transaction that is still open.
    drop(Object::take(object));
}

/// A transaction on a [`DbConn`]; rolled back when dropped.
pub struct DbTransaction<'a> {
    inner: Transaction<'a>,
    unanswered: &'a AtomicUsize,
}

impl DbTransaction<'_> {
    pub async fn commit(self) -> Result<(), PgError> {
        let result = self.inner.commit().await;
        self.unanswered.fetch_sub(1, Ordering::Relaxed);
        result
    }

    pub async fn rollback(self) -> Result<(), PgError> {
        let result = self.inner.rollback().await;
        self.unanswered.fetch_sub(1, Ordering::Relaxed);
        result
    }
}

impl<'a> Deref for DbTransaction<'a> {
    type Target = Transaction<'a>;

    fn deref(&self) -> &Transaction<'a> {
        &self.inner
    }
}

impl DerefMut for DbTransaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
