//! Stores wallet decisions and coordinates idempotent writes in SQLite.

use std::error::Error;
use std::time::Duration;

use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Connection, SqliteConnection, SqlitePool};
use thiserror::Error;
use uuid::Uuid;

use crate::domain::{AccountId, Balance, Deposit, IdempotencyKey, Outcome, Transfer, Wallet};
use crate::engine;

const TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS wallets (
        id TEXT PRIMARY KEY,
        balance INTEGER NOT NULL CHECK (balance >= 0),
        created_at TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS transactions (
        id TEXT PRIMARY KEY,
        idempotency_key TEXT NOT NULL UNIQUE,
        kind TEXT NOT NULL CHECK (kind IN ('deposit', 'transfer')),
        request TEXT NOT NULL,
        outcome TEXT NOT NULL,
        created_at TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS audit (
        id INTEGER PRIMARY KEY,
        transaction_id TEXT NOT NULL REFERENCES transactions(id),
        wallet_id TEXT NOT NULL REFERENCES wallets(id),
        delta INTEGER NOT NULL CHECK (delta <> 0),
        balance_before INTEGER NOT NULL CHECK (balance_before >= 0),
        balance_after INTEGER NOT NULL CHECK (balance_after >= 0),
        created_at TEXT NOT NULL
    ) STRICT",
];

/// An operation could not return an outcome. Business refusals are stored separately.
#[derive(Debug, Error)]
pub enum AppError {
    #[error("idempotency key is already used for a different request")]
    IdempotencyKeyConflict,
    #[error("database is busy")]
    Busy,
    #[error("internal error")]
    Internal(#[source] Box<dyn Error + Send + Sync>),
}

impl AppError {
    fn internal(error: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self::Internal(error.into())
    }
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        let primary_code = error
            .as_database_error()
            .and_then(|error| error.code())
            .and_then(|code| code.parse::<i32>().ok())
            .map(|code| code & 0xff);

        // SQLite stores the primary code in the low byte (5 = busy, 6 = locked).
        if matches!(error, sqlx::Error::PoolTimedOut) || matches!(primary_code, Some(5 | 6)) {
            Self::Busy
        } else {
            Self::internal(error)
        }
    }
}

/// The stored or newly committed outcome of a deposit or transfer.
#[derive(Debug, PartialEq, Eq)]
pub struct OperationResult {
    pub outcome: Outcome,
    /// True when the idempotency key matched an existing request.
    pub replayed: bool,
}

// The operation tag and request field order are part of the stored comparison format.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Operation {
    Deposit(Deposit),
    Transfer(Transfer),
}

/// Opens a SQLite pool and creates any missing tables.
///
/// # Errors
///
/// Returns an error if the URL is invalid or the database cannot be opened or initialized.
pub async fn connect(url: &str) -> Result<SqlitePool, AppError> {
    let options = url
        .parse::<SqliteConnectOptions>()?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .busy_timeout(TIMEOUT)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .acquire_timeout(TIMEOUT)
        .connect_with(options)
        .await?;

    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for statement in SCHEMA {
        sqlx::query(statement).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(pool)
}

/// Creates an empty wallet with a fresh UUIDv4.
pub async fn create_account(pool: &SqlitePool) -> Result<Wallet, AppError> {
    let id = AccountId::parse(&Uuid::new_v4().to_string()).map_err(AppError::internal)?;
    let balance = Balance::new(0).map_err(AppError::internal)?;
    sqlx::query("INSERT INTO wallets (id, balance, created_at) VALUES (?, ?, CURRENT_TIMESTAMP)")
        .bind(id.to_string())
        .bind(balance.paise())
        .execute(pool)
        .await?;
    Ok(Wallet { id, balance })
}

/// Reads the current balance. Returns `None` when the account is missing.
pub async fn get_account(pool: &SqlitePool, id: AccountId) -> Result<Option<Wallet>, AppError> {
    load_wallet(&mut *pool.acquire().await?, id).await
}

async fn load_wallet(
    connection: &mut SqliteConnection,
    id: AccountId,
) -> Result<Option<Wallet>, AppError> {
    let row = sqlx::query_as::<_, (i64,)>("SELECT balance FROM wallets WHERE id = ?")
        .bind(id.to_string())
        .fetch_optional(connection)
        .await?;
    row.map(|(paise,)| {
        let balance = Balance::new(paise).map_err(AppError::internal)?;
        Ok(Wallet { id, balance })
    })
    .transpose()
}

/// Commits a deposit decision or replays the original outcome for the same request.
///
/// # Errors
///
/// Returns an error on key conflict, database contention, or internal failure.
pub async fn deposit(
    pool: &SqlitePool,
    key: IdempotencyKey,
    request: Deposit,
) -> Result<OperationResult, AppError> {
    execute(pool, key, Operation::Deposit(request)).await
}

/// Commits a transfer decision or replays the original outcome, including both balances.
///
/// # Errors
///
/// Uses the same error rules as [`deposit`].
pub async fn transfer(
    pool: &SqlitePool,
    key: IdempotencyKey,
    request: Transfer,
) -> Result<OperationResult, AppError> {
    execute(pool, key, Operation::Transfer(request)).await
}

async fn execute(
    pool: &SqlitePool,
    key: IdempotencyKey,
    operation: Operation,
) -> Result<OperationResult, AppError> {
    // Dropping the caller's future detaches the task so it can finish.
    let pool = pool.clone();
    tokio::spawn(async move { transact(&pool, key, operation).await })
        .await
        .map_err(AppError::internal)?
}

async fn transact(
    pool: &SqlitePool,
    key: IdempotencyKey,
    operation: Operation,
) -> Result<OperationResult, AppError> {
    let mut connection = pool.acquire().await?;
    let result = transact_on(&mut connection, key, operation).await;
    if matches!(result, Err(AppError::Internal(_))) {
        // SQLite can roll back on its own, leaving SQLx's transaction state stale.
        connection.close_on_drop();
    }
    result
}

async fn transact_on(
    connection: &mut SqliteConnection,
    key: IdempotencyKey,
    operation: Operation,
) -> Result<OperationResult, AppError> {
    let request_json = serde_json::to_string(&operation).map_err(AppError::internal)?;
    // Lock writes before looking up the key so concurrent requests cannot both claim it.
    let mut tx = connection.begin_with("BEGIN IMMEDIATE").await?;

    let stored = sqlx::query_as::<_, (String, String)>(
        "SELECT request, outcome FROM transactions WHERE idempotency_key = ?",
    )
    .bind(key.as_str())
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((stored_request, stored_outcome)) = stored {
        tx.rollback().await?;
        if stored_request != request_json {
            return Err(AppError::IdempotencyKeyConflict);
        }
        return Ok(OperationResult {
            outcome: serde_json::from_str(&stored_outcome).map_err(AppError::internal)?,
            replayed: true,
        });
    }

    let id = Uuid::new_v4();
    let (kind, decision) = match operation {
        Operation::Deposit(request) => {
            let wallet = load_wallet(&mut tx, request.account_id).await?;
            ("deposit", engine::deposit(wallet.as_ref(), &request, id))
        }
        Operation::Transfer(request) => {
            let from = load_wallet(&mut tx, request.from).await?;
            let to = load_wallet(&mut tx, request.to).await?;
            (
                "transfer",
                engine::transfer(from.as_ref(), to.as_ref(), &request, id),
            )
        }
    };

    for change in &decision.effects.balance_changes {
        let updated = sqlx::query("UPDATE wallets SET balance = ? WHERE id = ?")
            .bind(change.after.paise())
            .bind(change.account_id.to_string())
            .execute(&mut *tx)
            .await?;
        if updated.rows_affected() != 1 {
            return Err(AppError::internal("expected to update exactly one wallet"));
        }
    }

    // Store refusals too. The transaction row must exist before its audit rows.
    let transaction_id = id.to_string();
    let outcome_json = serde_json::to_string(&decision.outcome).map_err(AppError::internal)?;
    sqlx::query(
        "INSERT INTO transactions (id, idempotency_key, kind, request, outcome, created_at)
         VALUES (?, ?, ?, ?, ?, CURRENT_TIMESTAMP)",
    )
    .bind(&transaction_id)
    .bind(key.as_str())
    .bind(kind)
    .bind(request_json)
    .bind(outcome_json)
    .execute(&mut *tx)
    .await?;

    for change in decision.effects.balance_changes {
        sqlx::query(
            "INSERT INTO audit
                (transaction_id, wallet_id, delta, balance_before, balance_after, created_at)
             VALUES (?, ?, ?, ?, ?, CURRENT_TIMESTAMP)",
        )
        .bind(&transaction_id)
        .bind(change.account_id.to_string())
        .bind(change.delta)
        .bind(change.before.paise())
        .bind(change.after.paise())
        .execute(&mut *tx)
        .await?;
    }

    #[cfg(feature = "fault-injection")]
    pause_at_checkpoint("before-commit", key.as_str()).await;
    tx.commit().await?;
    #[cfg(feature = "fault-injection")]
    pause_at_checkpoint("after-commit", key.as_str()).await;
    Ok(OperationResult {
        outcome: decision.outcome,
        replayed: false,
    })
}

#[cfg(feature = "fault-injection")]
async fn pause_at_checkpoint(phase: &str, key: &str) {
    use tokio::io::AsyncReadExt;

    if std::env::var("WALLET_TEST_CHECKPOINT").is_ok_and(|value| value == phase)
        && std::env::var("WALLET_TEST_KEY").is_ok_and(|value| value == key)
    {
        // The parent test kills the child or writes a byte to let the payment continue.
        println!("wallet-test: {phase}");
        let _ = tokio::io::stdin().read_u8().await;
    }
}
