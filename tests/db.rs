//! SQLite integration tests for persistence, retries, and concurrent writes.

use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tempfile::TempDir;
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use wallet::db::{self, AppError, OperationResult};
use wallet::domain::{
    AccountId, Amount, Deposit, IdempotencyKey, Outcome, Refusal, TransactionId, Transfer,
};

async fn database() -> (TempDir, SqlitePool) {
    // Keep one file per test so every pooled connection sees the same database.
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

async fn stored_json(pool: &SqlitePool, idempotency_key: &str) -> (String, String) {
    sqlx::query_as("SELECT request, outcome FROM transactions WHERE idempotency_key = ?")
        .bind(idempotency_key)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn audit_rows(
    pool: &SqlitePool,
    transaction_id: TransactionId,
) -> Vec<(String, i64, i64, i64)> {
    sqlx::query_as(
        "SELECT wallet_id, delta, balance_before, balance_after FROM audit
         WHERE transaction_id = ? ORDER BY id",
    )
    .bind(transaction_id.to_string())
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn connect_applies_required_settings_on_pooled_connections() {
    let (_dir, pool) = database().await;
    assert_eq!(pool.options().get_max_connections(), 8);
    assert_eq!(pool.options().get_acquire_timeout(), Duration::from_secs(5));

    // Hold both checkouts to verify settings on distinct connections.
    let first = pool.acquire().await.unwrap();
    let second = pool.acquire().await.unwrap();
    for mut connection in [first, second] {
        let (journal_mode,): (String,) = sqlx::query_as("PRAGMA journal_mode")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        let (foreign_keys,): (i64,) = sqlx::query_as("PRAGMA foreign_keys")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        let (synchronous,): (i64,) = sqlx::query_as("PRAGMA synchronous")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        let (busy_timeout,): (i64,) = sqlx::query_as("PRAGMA busy_timeout")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        assert_eq!(journal_mode, "wal");
        assert_eq!(foreign_keys, 1);
        assert_eq!(synchronous, 2); // FULL
        assert_eq!(busy_timeout, 5_000);
    }

    let wallet = db::create_account(&pool).await.unwrap();
    let error = sqlx::query(
        "INSERT INTO audit (transaction_id, wallet_id, delta, balance_before, balance_after, created_at)
         VALUES ('missing-transaction', ?, 1, 0, 1, CURRENT_TIMESTAMP)",
    )
    .bind(wallet.id.to_string())
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(
        error
            .as_database_error()
            .unwrap()
            .is_foreign_key_violation()
    );
}

#[tokio::test]
async fn connect_initializes_an_existing_database_without_discarding_rows() {
    let (dir, pool) = database().await;
    let account_id = db::create_account(&pool).await.unwrap().id;
    fund(&pool, account_id, 25, "funding").await;

    let second_pool = db::connect(&db_url(&dir)).await.unwrap();
    assert_eq!(balance(&second_pool, account_id).await, 25);
    assert_eq!(row_counts(&second_pool).await, (1, 1));
}

#[tokio::test]
async fn deposit_replay_returns_the_original_balance_and_has_no_effect() {
    let (_dir, pool) = database().await;
    let wallet = db::create_account(&pool).await.unwrap();
    assert_eq!(wallet.balance.paise(), 0);
    fund(&pool, wallet.id, 5, "seed").await;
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
    assert_eq!(original_balance.paise(), 30);

    // The replay must return the original balance after this deposit.
    fund(&pool, wallet.id, 10, "second").await;
    let replay = db::deposit(&pool, key("first"), request).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, first.outcome);
    assert_eq!(balance(&pool, wallet.id).await, 40);
    assert_eq!(row_counts(&pool).await, (3, 3));

    let (request_json, outcome_json) = stored_json(&pool, "first").await;
    assert_eq!(
        request_json,
        format!(
            r#"{{"kind":"deposit","account_id":"{}","amount":25}}"#,
            wallet.id
        )
    );
    assert_eq!(
        outcome_json,
        format!(
            r#"{{"deposit":{{"transaction_id":"{transaction_id}","account_id":"{account_id}","balance":30}}}}"#
        )
    );
    assert_eq!(
        audit_rows(&pool, transaction_id).await,
        [(wallet.id.to_string(), 25, 5, 30)]
    );
}

#[tokio::test]
async fn successful_transfer_replays_both_balances_without_moving_money_again() {
    let (_dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let to = db::create_account(&pool).await.unwrap().id;
    fund(&pool, from, 40, "funding").await;
    let request = transfer_request(from, to, 15);

    let first = db::transfer(&pool, key("t"), request).await.unwrap();
    assert!(!first.replayed);
    let Outcome::Transfer {
        transaction_id,
        from_balance,
        to_balance,
    } = first.outcome
    else {
        panic!("expected a successful transfer");
    };
    assert_eq!((from_balance.paise(), to_balance.paise()), (25, 15));
    let replay = db::transfer(&pool, key("t"), request).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, first.outcome);
    assert_eq!(
        (balance(&pool, from).await, balance(&pool, to).await),
        (25, 15)
    );
    assert_eq!(row_counts(&pool).await, (2, 3));

    assert_eq!(
        stored_json(&pool, "t").await,
        (
            format!(r#"{{"kind":"transfer","from":"{from}","to":"{to}","amount":15}}"#),
            format!(
                r#"{{"transfer":{{"transaction_id":"{transaction_id}","from_balance":25,"to_balance":15}}}}"#
            ),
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
    assert_eq!(
        stored_json(&pool, "original").await.1,
        r#"{"refused":"insufficient_funds"}"#
    );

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
    assert_eq!(
        stored_json(&pool, "missing").await.1,
        format!(r#"{{"refused":{{"account_not_found":{{"account_id":"{account_id}"}}}}}}"#)
    );
}

#[tokio::test]
async fn remaining_transfer_refusals_are_stored_and_replayed_without_effects() {
    let (_dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let full = db::create_account(&pool).await.unwrap().id;
    let missing = AccountId::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();
    fund(&pool, from, 10, "fund-source").await;
    fund(&pool, full, i64::MAX, "fund-destination").await;

    let cases = [
        (
            "same",
            from,
            Refusal::SameAccount,
            r#"{"refused":"same_account"}"#.to_owned(),
        ),
        (
            "missing-destination",
            missing,
            Refusal::AccountNotFound {
                account_id: missing,
            },
            format!(r#"{{"refused":{{"account_not_found":{{"account_id":"{missing}"}}}}}}"#),
        ),
        (
            "overflow",
            full,
            Refusal::BalanceOverflow,
            r#"{"refused":"balance_overflow"}"#.to_owned(),
        ),
    ];
    for (idempotency_key, to, refusal, json) in cases {
        let request = transfer_request(from, to, 1);
        let first = db::transfer(&pool, key(idempotency_key), request)
            .await
            .unwrap();
        assert!(!first.replayed);
        assert_eq!(first.outcome, Outcome::Refused(refusal));
        assert_eq!(stored_json(&pool, idempotency_key).await.1, json);

        let replay = db::transfer(&pool, key(idempotency_key), request)
            .await
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.outcome, first.outcome);
    }
    assert_eq!(
        (balance(&pool, from).await, balance(&pool, full).await),
        (10, i64::MAX)
    );
    assert_eq!(row_counts(&pool).await, (5, 2));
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
    assert_eq!(
        audit_rows(&pool, transaction_id).await,
        [(from.to_string(), -15, 40, 25), (to.to_string(), 15, 0, 15)]
    );
    assert_eq!(balance(&pool, from).await, 25);
    assert_eq!(balance(&pool, to).await, 15);
}

#[tokio::test]
async fn ignored_wallet_update_rolls_back_the_other_balance_change() {
    let (_dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let to = db::create_account(&pool).await.unwrap().id;
    fund(&pool, from, 40, "funding").await;

    // Allow the debit and suppress the credit to test rollback after a partial update.
    sqlx::query(
        "CREATE TRIGGER ignore_wallet_credit BEFORE UPDATE ON wallets
         WHEN NEW.balance > OLD.balance BEGIN SELECT RAISE(IGNORE); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let error = db::transfer(&pool, key("transfer"), transfer_request(from, to, 15))
        .await
        .unwrap_err();
    let AppError::Internal(source) = error else {
        panic!("expected an internal error, got {error:?}");
    };
    assert!(source.to_string().contains("exactly one wallet"));
    assert_eq!(
        (balance(&pool, from).await, balance(&pool, to).await),
        (40, 0)
    );
    assert_eq!(row_counts(&pool).await, (1, 1));
}

#[tokio::test]
async fn cancelling_the_caller_does_not_discard_the_pending_deposit() {
    let (_dir, pool) = database().await;
    let account_id = db::create_account(&pool).await.unwrap().id;
    let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    {
        let operation = db::deposit(
            &pool,
            key("cancelled-caller"),
            deposit_request(account_id, 25),
        );
        tokio::pin!(operation);
        tokio::select! {
            biased;
            // Poll once to spawn the deposit before dropping the caller.
            result = &mut operation => panic!("deposit finished while another writer held the lock: {result:?}"),
            _ = std::future::ready(()) => {}
        }
    }
    assert_eq!(row_counts(&pool).await, (0, 0));
    writer.rollback().await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        while balance(&pool, account_id).await == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("deposit should commit after its caller is cancelled");
    assert_eq!(balance(&pool, account_id).await, 25);
    assert_eq!(row_counts(&pool).await, (1, 1));
}

#[tokio::test]
async fn writer_contention_and_pool_exhaustion_map_to_busy() {
    let (dir, pool) = database().await;
    let account_id = db::create_account(&pool).await.unwrap().id;
    // Use short timeouts to test lock contention and pool exhaustion.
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

async fn assert_one_original_outcome(mut tasks: JoinSet<OperationResult>) -> Outcome {
    let first = tasks.join_next().await.unwrap().unwrap();
    let mut original_count = usize::from(!first.replayed);
    while let Some(result) = tasks.join_next().await {
        let result = result.unwrap();
        original_count += usize::from(!result.replayed);
        assert_eq!(result.outcome, first.outcome);
    }
    assert_eq!(original_count, 1);
    first.outcome
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicate_deposits_apply_exactly_once() {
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

    assert!(matches!(
        assert_one_original_outcome(tasks).await,
        Outcome::Deposit { account_id, balance, .. }
            if account_id == wallet.id && balance.paise() == 25
    ));
    assert_eq!(balance(&pool, wallet.id).await, 25);
    assert_eq!(row_counts(&pool).await, (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicate_transfers_apply_exactly_once() {
    const TASKS: usize = 12;
    let (_dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let to = db::create_account(&pool).await.unwrap().id;
    // Fund enough for two transfers so a duplicate debit would change both balances.
    fund(&pool, from, 40, "funding").await;
    let request = transfer_request(from, to, 15);
    let start = Arc::new(Barrier::new(TASKS));
    let mut tasks = JoinSet::new();
    for _ in 0..TASKS {
        let (pool, start) = (pool.clone(), Arc::clone(&start));
        tasks.spawn(async move {
            start.wait().await;
            db::transfer(&pool, key("same"), request).await.unwrap()
        });
    }

    assert!(matches!(
        assert_one_original_outcome(tasks).await,
        Outcome::Transfer { from_balance, to_balance, .. }
            if (from_balance.paise(), to_balance.paise()) == (25, 15)
    ));
    assert_eq!(
        (balance(&pool, from).await, balance(&pool, to).await),
        (25, 15)
    );
    assert_eq!(row_counts(&pool).await, (2, 3));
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
    // The deposit and three successes create audit rows. All refusals are stored.
    assert_eq!(row_counts(&pool).await, (13, 7));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_transfers_in_both_directions_conserve_money() {
    const TASKS: i64 = 12;
    let (_dir, pool) = database().await;
    let a = db::create_account(&pool).await.unwrap().id;
    let b = db::create_account(&pool).await.unwrap().id;
    fund(&pool, a, 10, "fund-a").await;
    let start = Arc::new(Barrier::new(usize::try_from(TASKS).unwrap()));
    let mut tasks = JoinSet::new();
    for index in 0..TASKS {
        let (pool, start) = (pool.clone(), Arc::clone(&start));
        // The initial balance and four reverse transfers can fund at most six forward transfers.
        let request = if index % 3 == 0 {
            transfer_request(b, a, 5)
        } else {
            transfer_request(a, b, 5)
        };
        tasks.spawn(async move {
            start.wait().await;
            db::transfer(&pool, key(&format!("transfer-{index}")), request)
                .await
                .unwrap()
        });
    }

    let mut successes = 0;
    let mut refusals = 0;
    while let Some(result) = tasks.join_next().await {
        match result.unwrap().outcome {
            Outcome::Transfer {
                from_balance,
                to_balance,
                ..
            } => {
                assert_eq!(from_balance.paise() + to_balance.paise(), 10);
                successes += 1;
            }
            Outcome::Refused(Refusal::InsufficientFunds) => refusals += 1,
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    assert!(successes > 0 && refusals > 0);
    assert_eq!(successes + refusals, TASKS);
    let a_balance = balance(&pool, a).await;
    let b_balance = balance(&pool, b).await;
    assert!(a_balance >= 0 && b_balance >= 0);
    assert_eq!(a_balance + b_balance, 10);
    assert_eq!(row_counts(&pool).await, (1 + TASKS, 1 + 2 * successes));
    for (wallet_id, expected) in [(a, a_balance), (b, b_balance)] {
        let (audit_sum,): (i64,) =
            sqlx::query_as("SELECT COALESCE(SUM(delta), 0) FROM audit WHERE wallet_id = ?")
                .bind(wallet_id.to_string())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(audit_sum, expected, "audit total for wallet {wallet_id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn randomized_concurrent_transfers_conserve_money_and_reconcile_audit() {
    const SEED: u64 = 0x5EED;
    const TASKS: usize = 64;
    let (_dir, pool) = database().await;
    let mut wallets = Vec::new();
    let mut deposits = 0;
    let mut deposited = 0;
    for (index, paise) in [17, 0, 14, 6, 0, 9].into_iter().enumerate() {
        let id = db::create_account(&pool).await.unwrap().id;
        wallets.push(id);
        if paise > 0 {
            fund(&pool, id, paise, &format!("fund-{index}")).await;
            deposits += 1;
            deposited += paise;
        }
    }

    let mut rng = fastrand::Rng::with_seed(SEED);
    // The small transfer can succeed even if every other request is refused.
    // The oversized transfer must fail in every execution order.
    let mut requests = vec![
        transfer_request(wallets[0], wallets[1], 1),
        transfer_request(wallets[0], wallets[1], deposited + 1),
    ];
    while requests.len() < TASKS {
        let from = rng.usize(..wallets.len());
        let to = (from + rng.usize(1..wallets.len())) % wallets.len();
        requests.push(transfer_request(
            wallets[from],
            wallets[to],
            rng.i64(1..=28),
        ));
    }
    rng.shuffle(&mut requests);

    let start = Arc::new(Barrier::new(TASKS));
    let mut tasks = JoinSet::new();
    for (index, request) in requests.into_iter().enumerate() {
        let (pool, start) = (pool.clone(), Arc::clone(&start));
        tasks.spawn(async move {
            start.wait().await;
            let result = db::transfer(&pool, key(&format!("random-{index}")), request)
                .await
                .unwrap_or_else(|error| panic!("seed {SEED:#x}, transfer {index}: {error:?}"));
            assert!(!result.replayed, "each transfer uses a distinct key");
            result.outcome
        });
    }

    let mut successes = 0;
    let mut refusals = 0;
    while let Some(result) = tasks.join_next().await {
        match result.unwrap() {
            Outcome::Transfer { .. } => successes += 1,
            Outcome::Refused(Refusal::InsufficientFunds) => refusals += 1,
            other => panic!("seed {SEED:#x}: unexpected outcome {other:?}"),
        }
    }
    let attempts = i64::try_from(TASKS).unwrap();
    assert_eq!(successes + refusals, attempts);
    assert!(successes > 0 && refusals > 0);
    assert_eq!(
        row_counts(&pool).await,
        (deposits + attempts, deposits + 2 * successes)
    );

    // Include wallets with no audit rows so a zero balance is checked too.
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT wallets.id, wallets.balance, COALESCE(SUM(audit.delta), 0)
         FROM wallets LEFT JOIN audit ON audit.wallet_id = wallets.id
         GROUP BY wallets.id, wallets.balance",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), wallets.len());
    let total: i64 = rows.iter().map(|(_, balance, _)| balance).sum();
    assert_eq!(total, deposited, "seed {SEED:#x}");
    for (id, balance, audit_sum) in rows {
        assert!(balance >= 0, "seed {SEED:#x}, wallet {id}");
        assert_eq!(audit_sum, balance, "seed {SEED:#x}, wallet {id}");
    }
}

#[tokio::test]
async fn reopening_database_preserves_balances_audit_and_replay() {
    let (dir, pool) = database().await;
    let from = db::create_account(&pool).await.unwrap().id;
    let to = db::create_account(&pool).await.unwrap().id;
    fund(&pool, from, 40, "fund").await;
    let request = transfer_request(from, to, 15);
    let paid = db::transfer(&pool, key("paid"), request).await.unwrap();
    let Outcome::Transfer { transaction_id, .. } = paid.outcome else {
        panic!("expected a successful transfer");
    };
    assert!(!paid.replayed);
    let insufficient = transfer_request(from, to, 26);
    let refused = db::transfer(&pool, key("refused"), insufficient)
        .await
        .unwrap();
    assert_eq!(
        refused.outcome,
        Outcome::Refused(Refusal::InsufficientFunds)
    );
    assert!(!refused.replayed);

    // Close every connection before opening a new pool on the same file.
    pool.close().await;
    drop(pool);
    let reopened = db::connect(&db_url(&dir)).await.unwrap();

    let replayed_payment = db::transfer(&reopened, key("paid"), request).await.unwrap();
    assert!(replayed_payment.replayed);
    assert_eq!(replayed_payment.outcome, paid.outcome);
    let replayed_refusal = db::transfer(&reopened, key("refused"), insufficient)
        .await
        .unwrap();
    assert!(replayed_refusal.replayed);
    assert_eq!(replayed_refusal.outcome, refused.outcome);
    assert_eq!(
        (balance(&reopened, from).await, balance(&reopened, to).await),
        (25, 15)
    );
    assert_eq!(row_counts(&reopened).await, (3, 3));
    assert_eq!(
        audit_rows(&reopened, transaction_id).await,
        [(from.to_string(), -15, 40, 25), (to.to_string(), 15, 0, 15)]
    );
}
