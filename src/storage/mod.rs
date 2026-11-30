//! Relational storage shared with the TypeScript bot.
//!
//! One `StorageKey` row owns each dataset; per-key mutations are serialised in-process and
//! wrapped in a transaction, so concurrent read-modify-write updates cannot interleave.
//! Connection failures latch a terminal error and request shutdown; a latched error is never
//! reset while the process runs.

mod db;
mod model;
mod relational;

pub use db::{DatabaseUrl, DatabaseUrlError, SslAccept, parse_database_url};
pub use model::{
    InvalidData, Key, LevelSystemData, LevelTotals, ReactionRoleEntry, ReactionRoleMessage, Value,
};

use std::fmt;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use sqlx::MySqlPool;
use tokio::sync::{Mutex, MutexGuard};

use crate::logger::root;

/// Bounds a transaction so a stuck statement cannot hold a key lock (and shutdown) forever.
const TRANSACTION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageError {
    Unavailable,
    AlreadyInitialized,
    Initialization,
    Read,
    Mutation,
    Timeout,
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => {
                "Storage unavailable; stop the bot and inspect database access before restarting"
            }
            Self::AlreadyInitialized => "Storage already initialized",
            Self::Initialization => {
                "Storage initialization failed; check database configuration and schema deployment before startup"
            }
            Self::Read => "Storage read failed",
            Self::Mutation => "Storage mutation failed",
            Self::Timeout => "Storage transaction timed out",
        })
    }
}

impl std::error::Error for StorageError {}

type FailureCallback = Arc<dyn Fn() + Send + Sync>;

struct State {
    pool: Option<MySqlPool>,
    terminal: Option<StorageError>,
    initializing: bool,
    closing: bool,
    on_failure: Option<FailureCallback>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        pool: None,
        terminal: None,
        initializing: false,
        closing: false,
        on_failure: None,
    })
});

static KEY_LOCKS: LazyLock<[Mutex<()>; 5]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::new(())));

fn key_index(key: Key) -> usize {
    Key::ALL
        .into_iter()
        .position(|candidate| candidate == key)
        .expect("key is listed in Key::ALL")
}

fn key_lock(key: Key) -> &'static Mutex<()> {
    &KEY_LOCKS[key_index(key)]
}

/// Registers the shutdown request raised by a latched storage failure.
pub async fn on_storage_failure(callback: FailureCallback) {
    STATE.lock().await.on_failure = Some(callback);
}

/// Latches once, logs credential-safe, and defers the shutdown request so callers holding a
/// key lock cannot deadlock against it.
async fn fail() -> StorageError {
    let callback = {
        let mut state = STATE.lock().await;
        if state.terminal.is_some() {
            return StorageError::Unavailable;
        }
        state.terminal = Some(StorageError::Unavailable);
        state.on_failure.clone()
    };
    root().scope("storage").error(StorageError::Unavailable);
    if let Some(callback) = callback {
        tokio::spawn(async move { callback() });
    }
    StorageError::Unavailable
}

async fn available() -> Result<MySqlPool, StorageError> {
    let state = STATE.lock().await;
    if let Some(terminal) = state.terminal {
        return Err(terminal);
    }
    state.pool.clone().ok_or(StorageError::Unavailable)
}

async fn set_initializing(value: bool) {
    STATE.lock().await.initializing = value;
}

/// sqlx does not classify MariaDB errnos generically. Pool/TLS/I/O failures and SQLSTATE
/// class 08 (connection exception) are terminal; other database errors are reported per call
/// so one bad query cannot take the bot down.
fn is_connection(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_) => true,
        sqlx::Error::Database(error) => error.code().is_some_and(|code| code.starts_with("08")),
        _ => false,
    }
}

async fn map_error(error: sqlx::Error, fallback: StorageError) -> StorageError {
    root().scope("storage").error_with(fallback, &error);
    if is_connection(&error) {
        fail().await
    } else {
        fallback
    }
}

/// Connects, verifies the connection and installs the pool.
pub async fn init(spec: &DatabaseUrl) -> Result<(), StorageError> {
    {
        let mut state = STATE.lock().await;
        if state.pool.is_some() || state.initializing {
            return Err(StorageError::AlreadyInitialized);
        }
        // a terminal failure is never reset in a running process.
        if let Some(terminal) = state.terminal {
            return Err(terminal);
        }
        if state.closing {
            return Err(StorageError::Unavailable);
        }
        state.initializing = true;
    }

    let pool = match db::connect(spec).await {
        Ok(pool) => pool,
        Err(_) => {
            // credential-safe: the underlying error can contain connection details.
            set_initializing(false).await;
            return Err(fail().await);
        }
    };
    if let Err(error) = sqlx::query("SELECT 1").execute(&pool).await {
        root()
            .scope("storage")
            .error_with(StorageError::Initialization, &error);
        pool.close().await;
        set_initializing(false).await;
        return Err(fail().await);
    }

    let closed_meanwhile = {
        let mut state = STATE.lock().await;
        state.initializing = false;
        if state.closing {
            true
        } else {
            state.pool = Some(pool.clone());
            false
        }
    };
    if closed_meanwhile {
        pool.close().await;
        return Err(StorageError::Unavailable);
    }

    root().scope("storage").info("Storage ready");
    Ok(())
}

/// Stops accepting work, waits for in-flight mutations, then closes the pool.
pub async fn close() {
    STATE.lock().await.closing = true;

    let mut guards: Vec<MutexGuard<'static, ()>> = Vec::with_capacity(Key::ALL.len());
    for key in Key::ALL {
        guards.push(key_lock(key).lock().await);
    }
    let pool = STATE.lock().await.pool.take();
    drop(guards);

    if let Some(pool) = pool {
        pool.close().await;
    }
}

/// Fails fast before work that requires storage.
pub async fn assert_storage_ready() -> Result<(), StorageError> {
    let state = STATE.lock().await;
    if state.closing {
        return Err(StorageError::Unavailable);
    }
    if let Some(terminal) = state.terminal {
        return Err(terminal);
    }
    state
        .pool
        .as_ref()
        .map(|_| ())
        .ok_or(StorageError::Unavailable)
}

async fn begin(
    pool: &MySqlPool,
    fallback: StorageError,
) -> Result<sqlx::Transaction<'_, sqlx::MySql>, StorageError> {
    // shortcut: relies on the server default isolation level (REPEATABLE READ on MariaDB and
    // MySQL); set it explicitly if a deployment overrides the default.
    match pool.begin().await {
        Ok(tx) => Ok(tx),
        Err(error) => Err(map_error(error, fallback).await),
    }
}

async fn guard_closing() -> Result<(), StorageError> {
    if STATE.lock().await.closing {
        Err(StorageError::Unavailable)
    } else {
        Ok(())
    }
}

/// Reads one dataset. `Ok(None)` means the key has never been stored.
pub async fn get(key: Key) -> Result<Option<Value>, StorageError> {
    let work = async {
        let pool = available().await?;
        guard_closing().await?;

        let mut tx = begin(&pool, StorageError::Read).await?;
        let value = match relational::read(&mut tx, key).await {
            Ok(value) => value,
            Err(error) => return Err(map_error(error, StorageError::Read).await),
        };
        if let Err(error) = tx.commit().await {
            return Err(map_error(error, StorageError::Read).await);
        }
        Ok(value)
    };
    match tokio::time::timeout(TRANSACTION_TIMEOUT, work).await {
        Ok(result) => result,
        Err(_) => {
            root().scope("storage").error(StorageError::Timeout);
            Err(StorageError::Timeout)
        }
    }
}

/// Replaces a dataset wholesale.
pub async fn set(key: Key, value: Value) -> Result<bool, StorageError> {
    update(key, move |_| value).await
}

/// Atomic read-modify-write. The updater runs inside the per-key critical section and must be
/// synchronous; it receives `None` when the key has never been stored.
pub async fn update<F>(key: Key, update: F) -> Result<bool, StorageError>
where
    F: FnOnce(Option<&Value>) -> Value,
{
    let _guard = key_lock(key).lock().await;
    let work = async {
        let pool = available().await?;
        guard_closing().await?;

        let mut tx = begin(&pool, StorageError::Mutation).await?;
        let current = match relational::read(&mut tx, key).await {
            Ok(current) => current,
            Err(error) => return Err(map_error(error, StorageError::Mutation).await),
        };
        let next = update(current.as_ref());

        if let Err(error) = next.validate_for(key) {
            root()
                .scope("storage")
                .error_with("Storage mutation rejected", error);
            let _ = tx.rollback().await;
            return Ok(false);
        }

        if let Err(error) = relational::replace(&mut tx, key, &next).await {
            return Err(map_error(error, StorageError::Mutation).await);
        }
        if let Err(error) = tx.commit().await {
            return Err(map_error(error, StorageError::Mutation).await);
        }
        Ok(true)
    };
    match tokio::time::timeout(TRANSACTION_TIMEOUT, work).await {
        Ok(result) => result,
        Err(_) => {
            root().scope("storage").error(StorageError::Timeout);
            Err(StorageError::Timeout)
        }
    }
}

/// Deletes a dataset. `Ok(false)` means it did not exist.
pub async fn remove(key: Key) -> Result<bool, StorageError> {
    let _guard = key_lock(key).lock().await;
    let work = async {
        let pool = available().await?;
        guard_closing().await?;

        let mut tx = begin(&pool, StorageError::Mutation).await?;
        let removed = match relational::erase(&mut tx, key).await {
            Ok(removed) => removed,
            Err(error) => return Err(map_error(error, StorageError::Mutation).await),
        };
        if let Err(error) = tx.commit().await {
            return Err(map_error(error, StorageError::Mutation).await);
        }
        Ok(removed)
    };
    match tokio::time::timeout(TRANSACTION_TIMEOUT, work).await {
        Ok(result) => result,
        Err(_) => {
            root().scope("storage").error(StorageError::Timeout);
            Err(StorageError::Timeout)
        }
    }
}
