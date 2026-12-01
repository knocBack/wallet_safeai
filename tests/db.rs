use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tempfile::TempDir;
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use wallet::db::{self, AppError, OperationResult};
use wallet::domain::{AccountId, Amount, Deposit, IdempotencyKey, Outcome, Refusal, Transfer};

async fn database() -> (TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::connect(&db_url(&dir)).await.unwrap();
    (dir, pool)
}

fn db_url(dir: &TempDir) -> String {
    format!("sqlite://{}", dir.path().join("wallet.db").display())
}

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::parse(value).unwrap()
}

fn deposit_request(account_id: AccountId, amount: i64) -> Deposit {
    Deposit {
        account_id,
        amount: Amount::new(amount).unwrap(),
    }
}

fn transfer_request(from: AccountId, to: AccountId, amount: i64) -> Transfer {
    Transfer {
        from,
        to,
        amount: Amount::new(amount).unwrap(),
    }
}

async fn balance(pool: &SqlitePool, id: AccountId) -> i64 {
    db::get_account(pool, id)
        .await
        .unwrap()
        .unwrap()
        .balance
        .paise()
}

async fn fund(pool: &SqlitePool, id: AccountId, paise: i64, idempotency_key: &str) {
    let result = db::deposit(pool, key(idempotency_key), deposit_request(id, paise))
        .await
        .unwrap();
    assert!(matches!(result.outcome, Outcome::Deposit { .. }));
    assert!(!result.replayed);
}

async fn row_counts(pool: &SqlitePool) -> (i64, i64) {
    sqlx::query_as("SELECT (SELECT count(*) FROM transactions), (SELECT count(*) FROM audit)")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn deposit_replay_returns_the_original_balance_and_has_no_effect() {
    let (_dir, pool) = database().await;
    let wallet = db::create_account(&pool).await.unwrap();
    assert_eq!(wallet.balance.paise(), 0);
    let request = deposit_request(wallet.id, 25);
    let first = db::deposit(&pool, key("first"), request).await.unwrap();
    assert!(!first.replayed);
    let Outcome::Deposit {
        transaction_id,
        account_id,
        balance: original_balance,
    } = first.outcome
    else {
        panic!("expected a successful deposit");
    };
    assert_eq!(account_id, wallet.id);
    assert_eq!(original_balance.paise(), 25);

    fund(&pool, wallet.id, 10, "second").await;
    let replay = db::deposit(&pool, key("first"), request).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, first.outcome);
    assert_eq!(balance(&pool, wallet.id).await, 35);
    assert_eq!(row_counts(&pool).await, (2, 2));

    let (request_json,): (String,) =
        sqlx::query_as("SELECT request FROM transactions WHERE id = ?")
            .bind(transaction_id.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        request_json,
        format!(
            r#"{{"kind":"deposit","account_id":"{}","amount":25}}"#,
            wallet.id
        )
    );
}

#[tokio::test]
async fn a_key_conflicts_with_changed_parameters_or_operation() {
    let (_dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let to = db::create_account(&pool).await.unwrap().id;
    fund(&pool, from, 10, "shared").await;

    assert!(matches!(
        db::deposit(&pool, key("shared"), deposit_request(from, 20)).await,
        Err(AppError::IdempotencyKeyConflict)
    ));
    assert!(matches!(
        db::transfer(&pool, key("shared"), transfer_request(from, to, 10)).await,
        Err(AppError::IdempotencyKeyConflict)
    ));
    assert_eq!(balance(&pool, from).await, 10);
    assert_eq!(balance(&pool, to).await, 0);
    assert_eq!(row_counts(&pool).await, (1, 1));
}

#[tokio::test]
async fn refused_transfer_is_replayed_after_funding_and_a_new_key_can_succeed() {
    let (_dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let to = db::create_account(&pool).await.unwrap().id;
    let request = transfer_request(from, to, 25);

    let first = db::transfer(&pool, key("original"), request).await.unwrap();
    assert_eq!(
        first,
        OperationResult {
            outcome: Outcome::Refused(Refusal::InsufficientFunds),
            replayed: false,
        }
    );
    assert_eq!(row_counts(&pool).await, (1, 0));

    fund(&pool, from, 25, "funding").await;
    let replay = db::transfer(&pool, key("original"), request).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, first.outcome);
    assert_eq!(balance(&pool, from).await, 25);
    assert_eq!(balance(&pool, to).await, 0);

    let moved = db::transfer(&pool, key("retry"), request).await.unwrap();
    assert!(!moved.replayed);
    assert!(matches!(moved.outcome, Outcome::Transfer { .. }));
    assert_eq!(balance(&pool, from).await, 0);
    assert_eq!(balance(&pool, to).await, 25);
    assert_eq!(row_counts(&pool).await, (3, 3));
}

#[tokio::test]
async fn missing_account_refusal_is_persisted_and_replayed() {
    let (_dir, pool) = database().await;
    let account_id = AccountId::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();
    assert_eq!(db::get_account(&pool, account_id).await.unwrap(), None);
    let request = deposit_request(account_id, 10);

    let first = db::deposit(&pool, key("missing"), request).await.unwrap();
    assert!(!first.replayed);
    assert_eq!(
        first.outcome,
        Outcome::Refused(Refusal::AccountNotFound { account_id })
    );
    let replay = db::deposit(&pool, key("missing"), request).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, first.outcome);
    assert_eq!(row_counts(&pool).await, (1, 0));
}

#[tokio::test]
async fn audit_insert_failure_rolls_back_the_entire_transfer() {
    let (_dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let to = db::create_account(&pool).await.unwrap().id;
    fund(&pool, from, 40, "funding").await;

    // The debit audit insert succeeds before the credit audit insert fails.
    sqlx::query(
        "CREATE TRIGGER fail_credit_audit BEFORE INSERT ON audit
         WHEN NEW.delta > 0 BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();

    let request = transfer_request(from, to, 15);
    let error = db::transfer(&pool, key("transfer"), request)
        .await
        .unwrap_err();
    let AppError::Internal(source) = error else {
        panic!("expected an internal error, got {error:?}");
    };
    assert!(source.to_string().contains("test audit failure"));
    assert_eq!(balance(&pool, from).await, 40);
    assert_eq!(balance(&pool, to).await, 0);
    assert_eq!(row_counts(&pool).await, (1, 1));

    sqlx::query("DROP TRIGGER fail_credit_audit")
        .execute(&pool)
        .await
        .unwrap();
    let retry = db::transfer(&pool, key("transfer"), request).await.unwrap();
    assert!(!retry.replayed);
    let Outcome::Transfer { transaction_id, .. } = retry.outcome else {
        panic!("expected a successful transfer");
    };
    assert_eq!(row_counts(&pool).await, (2, 3));
    let audit: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT wallet_id, delta, balance_before, balance_after FROM audit
         WHERE transaction_id = ? ORDER BY id",
    )
    .bind(transaction_id.to_string())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        [(from.to_string(), -15, 40, 25), (to.to_string(), 15, 0, 15)]
    );
    assert_eq!(balance(&pool, from).await, 25);
    assert_eq!(balance(&pool, to).await, 15);
}

#[tokio::test]
async fn writer_contention_and_pool_exhaustion_map_to_busy() {
    let (dir, pool) = database().await;
    let account_id = db::create_account(&pool).await.unwrap().id;
    // Use short timeouts on this secondary pool to exercise both error paths quickly.
    let options = db_url(&dir)
        .parse::<SqliteConnectOptions>()
        .unwrap()
        .busy_timeout(Duration::from_millis(20));
    let contender = SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(1))
        .connect_with(options)
        .await
        .unwrap();
    let request = deposit_request(account_id, 10);

    let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    assert!(matches!(
        db::deposit(&contender, key("contended"), request).await,
        Err(AppError::Busy)
    ));
    writer.rollback().await.unwrap();

    let connection = contender.acquire().await.unwrap();
    assert!(matches!(
        db::deposit(&contender, key("contended"), request).await,
        Err(AppError::Busy)
    ));
    drop(connection);
    assert_eq!(row_counts(&pool).await, (0, 0));

    let retry = db::deposit(&pool, key("contended"), request).await.unwrap();
    assert!(!retry.replayed);
    assert_eq!(balance(&pool, account_id).await, 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicates_apply_exactly_once() {
    const TASKS: usize = 12;
    let (_dir, pool) = database().await;
    let wallet = db::create_account(&pool).await.unwrap();
    let request = deposit_request(wallet.id, 25);
    let start = Arc::new(Barrier::new(TASKS));
    let mut tasks = JoinSet::new();
    for _ in 0..TASKS {
        let (pool, start) = (pool.clone(), Arc::clone(&start));
        tasks.spawn(async move {
            start.wait().await;
            db::deposit(&pool, key("same"), request).await.unwrap()
        });
    }

    let mut original_count = 0;
    let mut outcome = None;
    while let Some(result) = tasks.join_next().await {
        let result = result.unwrap();
        if !result.replayed {
            original_count += 1;
        }
        if let Some(first) = &outcome {
            assert_eq!(&result.outcome, first);
        } else {
            outcome = Some(result.outcome);
        }
    }
    assert!(matches!(
        outcome,
        Some(Outcome::Deposit { account_id, balance, .. })
            if account_id == wallet.id && balance.paise() == 25
    ));
    assert_eq!(original_count, 1);
    assert_eq!(balance(&pool, wallet.id).await, 25);
    assert_eq!(row_counts(&pool).await, (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_overspend_only_commits_funded_transfers() {
    const TASKS: usize = 12;
    let (_dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let to = db::create_account(&pool).await.unwrap().id;
    fund(&pool, from, 100, "funding").await;
    let request = transfer_request(from, to, 30);
    let start = Arc::new(Barrier::new(TASKS));
    let mut tasks = JoinSet::new();
    for index in 0..TASKS {
        let (pool, start) = (pool.clone(), Arc::clone(&start));
        tasks.spawn(async move {
            start.wait().await;
            db::transfer(&pool, key(&format!("overspend-{index}")), request)
                .await
                .unwrap()
        });
    }

    let mut successes = 0;
    while let Some(result) = tasks.join_next().await {
        match result.unwrap().outcome {
            Outcome::Transfer { .. } => successes += 1,
            Outcome::Refused(Refusal::InsufficientFunds) => {}
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    assert_eq!(successes, 3);
    assert_eq!(balance(&pool, from).await, 10);
    assert_eq!(balance(&pool, to).await, 90);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_transfers_in_both_directions_conserve_money() {
    const TASKS: usize = 12;
    let (_dir, pool) = database().await;
    let a = db::create_account(&pool).await.unwrap().id;
    let b = db::create_account(&pool).await.unwrap().id;
    fund(&pool, a, 60, "fund-a").await;
    fund(&pool, b, 40, "fund-b").await;
    let start = Arc::new(Barrier::new(TASKS));
    let mut tasks = JoinSet::new();
    for index in 0..TASKS {
        let (pool, start) = (pool.clone(), Arc::clone(&start));
        let request = if index % 2 == 0 {
            transfer_request(a, b, 5)
        } else {
            transfer_request(b, a, 5)
        };
        tasks.spawn(async move {
            start.wait().await;
            db::transfer(&pool, key(&format!("transfer-{index}")), request)
                .await
                .unwrap()
        });
    }

    while let Some(result) = tasks.join_next().await {
        assert!(matches!(result.unwrap().outcome, Outcome::Transfer { .. }));
    }
    let a_balance = balance(&pool, a).await;
    let b_balance = balance(&pool, b).await;
    assert!(a_balance >= 0 && b_balance >= 0);
    assert_eq!(a_balance + b_balance, 100);
    assert_eq!((a_balance, b_balance), (60, 40));
    assert_eq!(row_counts(&pool).await, (14, 26));
}
