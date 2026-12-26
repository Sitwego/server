use rand::{Rng, SeedableRng, prelude::StdRng};
pub use sea_orm::ConnectOptions;
use sea_orm::{
    DatabaseConnection, DatabaseTransaction, DbErr, IsolationLevel,
    TransactionTrait, entity::prelude::*,
};
pub use sqlx::{
    AnyConnection, Connection,
    migrate::{Migrate, Migration, MigrationSource},
};
use std::ops::Deref;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::Duration;
use tracing::warn;
use utils::*;
pub struct Database {
    options: ConnectOptions,
    pool: DatabaseConnection,
    rng: Mutex<StdRng>,
    executor: executor::Executor,
}

impl Database {
    pub async fn new(
        opt: ConnectOptions,
        executor: executor::Executor,
    ) -> Result<Self> {
        sqlx::any::install_default_drivers();
        Ok(Self {
            pool: sea_orm::Database::connect(opt.clone()).await?, // Connects to the database
            options: opt.clone(), // Store the ConnectOptions (cloned if necessary elsewhere)
            executor,
            rng: Mutex::new(StdRng::seed_from_u64(0)),
        })
    }

    /// Wrap an already-established [`DatabaseConnection`] — notably a
    /// `sea_orm::MockDatabase` connection in tests — without opening a real pool.
    /// The stored `ConnectOptions` are a placeholder; only `pool` is exercised.
    pub fn from_connection(
        pool: DatabaseConnection,
        executor: executor::Executor,
    ) -> Self {
        Self {
            options: ConnectOptions::new(String::new()),
            pool,
            rng: Mutex::new(StdRng::seed_from_u64(0)),
            executor,
        }
    }

    pub fn options(&self) -> &ConnectOptions {
        &self.options
    }

    pub fn conn(&self) -> &DatabaseConnection {
        &self.pool
    }

    pub async fn transaction<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: Send + Fn(TransactionHandle) -> Fut,
        Fut: Send + Future<Output = Result<T>>,
    {
        let body = async {
            let mut i = 0;
            loop {
                let (tx, result) = self.with_transaction(&f).await?; //.map_err(utils::Error::from)?;
                match result {
                    Ok(result) => match tx.commit().await {
                        Ok(()) => return Ok(result),
                        Err(error) => {
                            if !self
                                .retry_on_serialization_error(&error, i)
                                .await
                            {
                                return Err(utils::Error::from(error));
                            }
                        }
                    },
                    Err(error) => {
                        tx.rollback().await.map_err(utils::Error::from)?;
                        // Postgres usually aborts the loser of a conflict on a
                        // statement inside the body, not at commit. The whole
                        // transaction rolled back, so running it again is safe.
                        let retry = match database_cause(&error) {
                            Some(db_err) => {
                                self.retry_on_serialization_error(db_err, i)
                                    .await
                            }
                            None => false,
                        };
                        if !retry {
                            return Err(error);
                        }
                    }
                }
                i += 1;
            }
        };

        self.run(body).await
    }

    /// Waits before the next attempt and says whether to make one: only for a
    /// conflict Postgres expects the caller to retry, and only a few times, so
    /// a request under contention gives up in about a second, not hang.
    async fn retry_on_serialization_error(
        &self,
        err: &DbErr,
        attempt: usize,
    ) -> bool {
        const SLEEPS: [f32; 6] = [10., 20., 40., 80., 160., 320.];
        if !is_serialization_err(err) || attempt >= SLEEPS.len() {
            return false;
        }
        let delay = SLEEPS[attempt];
        let randomized_delay =
            delay * self.rng.lock().await.random_range(0.5..=2.0);
        warn!(
            attempt = attempt + 1,
            "retrying transaction after serialization error. delay: {} ms.",
            randomized_delay
        );
        self.executor
            .sleep(Duration::from_secs_f32(randomized_delay / 1000.))
            .await;
        true
    }

    pub async fn with_transaction<F, Fut, T>(
        &self,
        f: &F,
    ) -> Result<(DatabaseTransaction, Result<T>)>
    where
        F: Send + Fn(TransactionHandle) -> Fut,
        Fut: Send + Future<Output = Result<T>>,
    {
        let tx = self
            .pool
            .begin_with_config(Some(IsolationLevel::Serializable), None)
            .await?;

        let mut tx = Arc::new(Some(tx));
        let result = f(TransactionHandle(tx.clone())).await;
        let Some(tx) = Arc::get_mut(&mut tx).and_then(|tx| tx.take()) else {
            return Err(anyhow::anyhow!(
                "couldn't complete transaction because it's still in use"
            ))?;
        };

        Ok((tx, result))
    }

    async fn run<F, T>(&self, future: F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        future.await
    }
}

pub struct TransactionHandle(pub(crate) Arc<Option<DatabaseTransaction>>);
impl Deref for TransactionHandle {
    type Target = DatabaseTransaction;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().as_ref().expect(
            "TransactionHandle is in an invalid state: inner value is None",
        )
    }
}

/// The database error behind `err`, also when the body wrapped it, e.g. with
/// anyhow's `.context("...")`, which turns it into `Error::Internal`.
fn database_cause(err: &utils::Error) -> Option<&DbErr> {
    match err {
        utils::Error::Database(db_err) => Some(db_err),
        utils::Error::Internal(err) => {
            err.chain().find_map(|cause| cause.downcast_ref::<DbErr>())
        }
        utils::Error::Http(..) => None,
    }
}

/// Whether Postgres aborted the transaction so it can be retried as a whole:
/// SQLSTATE `40001` (could not serialize access) or `40P01` (deadlock).
///
/// Matched on the SQLSTATE: the message reads "could not serialize access",
/// which never contained the word "serialization", and a failed statement
/// arrives as `DbErr::Query` while a failed commit can arrive as `Exec`.
fn is_serialization_err(err: &DbErr) -> bool {
    let (DbErr::Query(RuntimeErr::SqlxError(e))
    | DbErr::Exec(RuntimeErr::SqlxError(e))
    | DbErr::Conn(RuntimeErr::SqlxError(e))) = err
    else {
        return false;
    };
    let code = e.as_database_error().and_then(|e| e.code());
    matches!(code.as_deref(), Some("40001" | "40P01"))
}
