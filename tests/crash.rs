//! Runs the real `wallet` binary on a temporary database, kills it with SIGKILL at
//! chosen points, restarts it on the same file, and checks what survived.

#![cfg(unix)]
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{HeaderMap, Request, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use wallet::domain::{Outcome, Refusal};

const LISTENING: &str = "Wallet API listening on http://";
const DEADLINE: Duration = Duration::from_secs(20);

/// Owns a child and reaps it even when a test panics.
struct Server {
    child: Child,
    addr: String,
    stdout: mpsc::UnboundedReceiver<String>,
}

impl Server {
    async fn start(database_url: &str, checkpoint: Option<(&str, &str)>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wallet"));
        command
            .env("DATABASE_URL", database_url)
            .env("WALLET_ADDR", "127.0.0.1:0")
            .env_remove("WALLET_TEST_CHECKPOINT")
            .env_remove("WALLET_TEST_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some((phase, key)) = checkpoint {
            command
                .env("WALLET_TEST_CHECKPOINT", phase)
                .env("WALLET_TEST_KEY", key)
                .stdin(Stdio::piped());
        }
        let mut child = command.spawn().unwrap();
        let output = child.stdout.take().unwrap();
        let (sender, stdout) = mpsc::unbounded_channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            addr: String::new(),
            stdout,
        };
        server.addr = server.wait_for_line(LISTENING).await;
        server
    }

    async fn wait_for_line(&mut self, prefix: &str) -> String {
        timeout(DEADLINE, async {
            while let Some(line) = self.stdout.recv().await {
                if let Some(rest) = line.strip_prefix(prefix) {
                    return rest.to_owned();
                }
            }
            panic!("wallet exited before printing {prefix:?}");
        })
        .await
        .unwrap_or_else(|_| panic!("wallet did not print {prefix:?} in time"))
    }

    #[cfg(feature = "fault-injection")]
    fn release_checkpoint(&mut self) {
        use std::io::Write;
        self.child.stdin.take().unwrap().write_all(b"1").unwrap();
    }

    async fn kill(&mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "wallet already exited"
        );
        self.child.kill().unwrap();
        let status = timeout(DEADLINE, async {
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return status;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("wallet did not exit after SIGKILL");
        assert_eq!(status.signal(), Some(9), "wallet must exit from SIGKILL");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Value,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }

    fn replayed(&self) -> bool {
        self.header("idempotent-replayed") == Some("true")
    }
}

#[derive(Debug, thiserror::Error)]
enum CallError {
    #[error("connect: {0}")]
    Connect(io::Error),
    #[error("HTTP exchange: {0}")]
    Exchange(#[from] hyper::Error),
    #[error("request timed out")]
    Timeout,
}

impl CallError {
    fn interrupted(&self) -> bool {
        match self {
            Self::Connect(error) => matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ),
            Self::Exchange(error) => !error.is_parse() && !error.is_user() && !error.is_timeout(),
            Self::Timeout => false,
        }
    }
}

/// Drive the connection inside the request future so dropping it closes the socket.
async fn send(
    addr: &str,
    method: &str,
    path: &str,
    key: Option<&str>,
    json: Option<Value>,
) -> Result<Reply, CallError> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, addr)
        .header(header::CONNECTION, "close");
    if let Some(key) = key {
        request = request.header("Idempotency-Key", key);
    }
    let body = if let Some(json) = json {
        request = request.header(header::CONTENT_TYPE, "application/json");
        Bytes::from(json.to_string())
    } else {
        Bytes::new()
    };
    let request = request.body(Full::new(body)).unwrap();

    timeout(DEADLINE, async {
        let socket = TcpStream::connect(addr).await.map_err(CallError::Connect)?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(socket)).await?;
        let receive = async {
            let response = sender.send_request(request).await?;
            let (parts, body) = response.into_parts();
            let bytes = body.collect().await?.to_bytes();
            assert_eq!(parts.headers[header::CONTENT_TYPE], "application/json");
            let body = serde_json::from_slice(&bytes).expect("complete response must contain JSON");
            Ok::<_, hyper::Error>(Reply {
                status: parts.status.as_u16(),
                headers: parts.headers,
                body,
            })
        };
        let (_, reply) = tokio::try_join!(connection, receive)?;
        Ok(reply)
    })
    .await
    .map_err(|_| CallError::Timeout)?
}

/// A payment, with wallets named by their index in the account list.
#[derive(Clone, Copy, Debug)]
enum Op {
    Deposit { account: usize, amount: i64 },
    Transfer { from: usize, to: usize, amount: i64 },
}

/// One payment key as the client saw it. `reply` is `None` while the outcome is unknown.
#[derive(Debug)]
struct Attempt {
    key: String,
    op: Op,
    reply: Option<Reply>,
}

async fn submit(addr: &str, accounts: &[String], key: &str, op: Op) -> Result<Reply, CallError> {
    match op {
        Op::Deposit { account, amount } => {
            let path = format!("/accounts/{}/deposits", accounts[account]);
            send(
                addr,
                "POST",
                &path,
                Some(key),
                Some(json!({ "amount": amount })),
            )
            .await
        }
        Op::Transfer { from, to, amount } => {
            let body = json!({ "from": accounts[from], "to": accounts[to], "amount": amount });
            send(addr, "POST", "/transfers", Some(key), Some(body)).await
        }
    }
}

async fn create_account(addr: &str) -> String {
    let reply = send(addr, "POST", "/accounts", None, None).await.unwrap();
    assert_eq!(reply.status, 201, "{}", reply.body);
    reply.body["id"].as_str().unwrap().to_owned()
}

async fn balance(addr: &str, id: &str) -> i64 {
    let reply = send(addr, "GET", &format!("/accounts/{id}"), None, None)
        .await
        .unwrap();
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.body["balance"].as_i64().unwrap()
}

fn database() -> (TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("wallet.db").display());
    (dir, url)
}

/// Opens a separate connection to the file, as another process would.
async fn inspect(url: &str) -> SqlitePool {
    SqlitePool::connect(url).await.unwrap()
}

/// In this append-only table, rowid gives the order of the serialized writes.
async fn stored_keys(url: &str) -> Vec<String> {
    let pool = inspect(url).await;
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT idempotency_key FROM transactions ORDER BY rowid")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    rows.into_iter().map(|(key,)| key).collect()
}

type TransactionRow = (String, String, String, String, i64, i64);

/// Checks the invariants that must hold after any crash, even before unknown
/// outcomes are retried.
async fn assert_consistent(url: &str, deposited: i64, history: &[Attempt]) {
    let pool = inspect(url).await;
    let (integrity,): (String,) = sqlx::query_as("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(integrity, "ok");
    let (orphans,): (i64,) = sqlx::query_as("SELECT count(*) FROM pragma_foreign_key_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(orphans, 0, "audit rows reference missing parents");

    // Each wallet's audit rows must form an unbroken chain from 0 to its balance,
    // which also makes the balance equal the sum of its deltas.
    let wallets: Vec<(String, i64)> = sqlx::query_as("SELECT id, balance FROM wallets")
        .fetch_all(&pool)
        .await
        .unwrap();
    let audit: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT wallet_id, delta, balance_before, balance_after FROM audit ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut running: HashMap<&str, i64> = HashMap::new();
    for (wallet, delta, before, after) in &audit {
        let current = running.entry(wallet.as_str()).or_insert(0);
        assert_eq!(*before, *current, "audit chain breaks for wallet {wallet}");
        assert_eq!(
            before + delta,
            *after,
            "audit row does not add up for {wallet}"
        );
        *current = *after;
    }
    let mut total = 0;
    for (id, balance) in &wallets {
        assert!(*balance >= 0, "wallet {id} is negative");
        let audited = running.get(id.as_str()).copied().unwrap_or(0);
        assert_eq!(
            audited, *balance,
            "wallet {id} differs from its audit trail"
        );
        total += balance;
    }
    assert_eq!(total, deposited, "money was created or destroyed");

    let rows: Vec<TransactionRow> = sqlx::query_as(
        "SELECT t.idempotency_key, t.id, t.kind, t.outcome, count(a.id), COALESCE(SUM(a.delta), 0)
         FROM transactions t LEFT JOIN audit a ON a.transaction_id = t.id
         GROUP BY t.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    let mut stored = HashMap::new();
    for (key, id, kind, outcome, entries, net) in rows {
        let outcome: Outcome = serde_json::from_str(&outcome).unwrap();
        match (kind.as_str(), &outcome) {
            (_, Outcome::Refused(_)) => {
                assert_eq!((entries, net), (0, 0), "refusal {key} has audit rows");
            }
            ("transfer", Outcome::Transfer { transaction_id, .. }) => {
                assert_eq!(transaction_id.to_string(), id, "{key}");
                assert_eq!(
                    (entries, net),
                    (2, 0),
                    "transfer {key} needs a matching debit and credit"
                );
            }
            ("deposit", Outcome::Deposit { transaction_id, .. }) => {
                assert_eq!(transaction_id.to_string(), id, "{key}");
                assert!(entries == 1 && net > 0, "deposit {key} needs one credit");
            }
            (other, _) => panic!("transaction {key} has unexpected kind or outcome: {other}"),
        }
        stored.insert(key, (id, outcome));
    }

    let sent: HashSet<&str> = history.iter().map(|attempt| attempt.key.as_str()).collect();
    for key in stored.keys() {
        assert!(
            sent.contains(key.as_str()),
            "stored key {key} was never sent"
        );
    }
    for attempt in history {
        let Some(reply) = &attempt.reply else {
            continue;
        };
        let Some((id, outcome)) = stored.get(&attempt.key) else {
            panic!("acknowledged key {} was lost", attempt.key);
        };
        if reply.status == 200 {
            assert_eq!(reply.body["transaction_id"], id.as_str(), "{}", attempt.key);
        }
        assert_eq!(summary(reply), stored_summary(outcome), "{}", attempt.key);
    }
}

/// A plain serial model of the wallet rules, independent of the engine.
struct Model {
    balances: Vec<i64>,
}

impl Model {
    fn apply(&mut self, op: Op, accounts: &[String]) -> (u16, Value) {
        match op {
            Op::Deposit { account, amount } => {
                self.balances[account] += amount;
                let balance = self.balances[account];
                (
                    200,
                    json!({ "account_id": accounts[account], "balance": balance }),
                )
            }
            Op::Transfer { from, to, amount } => {
                if self.balances[from] < amount {
                    return (422, json!("insufficient_funds"));
                }
                self.balances[from] -= amount;
                self.balances[to] += amount;
                let (from_balance, to_balance) = (self.balances[from], self.balances[to]);
                (
                    200,
                    json!({ "from_balance": from_balance, "to_balance": to_balance }),
                )
            }
        }
    }
}

/// Reduces a reply to what the model can predict: the body without the
/// server-generated transaction ID, or the error code.
fn summary(reply: &Reply) -> (u16, Value) {
    if reply.status == 200 {
        let mut body = reply.body.clone();
        body.as_object_mut().unwrap().remove("transaction_id");
        (200, body)
    } else {
        (reply.status, reply.body["error"]["code"].clone())
    }
}

fn stored_summary(outcome: &Outcome) -> (u16, Value) {
    match outcome {
        Outcome::Deposit {
            account_id,
            balance,
            ..
        } => (200, json!({ "account_id": account_id, "balance": balance })),
        Outcome::Transfer {
            from_balance,
            to_balance,
            ..
        } => (
            200,
            json!({ "from_balance": from_balance, "to_balance": to_balance }),
        ),
        Outcome::Refused(Refusal::InsufficientFunds) => (422, json!("insufficient_funds")),
        other => panic!("unexpected stored outcome: {other:?}"),
    }
}

/// Sends random transfers until the server stops answering. Sometimes it resends an
/// earlier key instead, and the replay must match the original reply.
async fn pay_until_killed(
    addr: String,
    accounts: Arc<Vec<String>>,
    prefix: String,
    seed: u64,
    acknowledged: Arc<AtomicUsize>,
    stopping: Arc<AtomicBool>,
) -> Vec<Attempt> {
    let mut rng = fastrand::Rng::with_seed(seed);
    let mut attempts: Vec<Attempt> = Vec::new();
    while !stopping.load(Ordering::Acquire) {
        // Every attempt stored so far has a reply, because the loop stops at the
        // first unknown outcome.
        if !attempts.is_empty() && rng.u8(..8) == 0 {
            let original = &attempts[rng.usize(..attempts.len())];
            let replay = match submit(&addr, &accounts, &original.key, original.op).await {
                Ok(replay) => replay,
                Err(error) if stopping.load(Ordering::Acquire) && error.interrupted() => break,
                Err(error) => panic!("{} replay failed: {error}", original.key),
            };
            let first = original.reply.as_ref().unwrap();
            assert!(replay.replayed(), "{} was not replayed", original.key);
            assert_eq!((replay.status, &replay.body), (first.status, &first.body));
            continue;
        }

        let from = rng.usize(..accounts.len());
        let to = (from + rng.usize(1..accounts.len())) % accounts.len();
        let op = Op::Transfer {
            from,
            to,
            amount: rng.i64(1..=40),
        };
        let key = format!("{prefix}-{}", attempts.len());
        match submit(&addr, &accounts, &key, op).await {
            Ok(reply) => {
                assert!(matches!(reply.status, 200 | 422), "{key}: {}", reply.body);
                assert!(!reply.replayed(), "{key} is a new key");
                acknowledged.fetch_add(1, Ordering::Release);
                attempts.push(Attempt {
                    key,
                    op,
                    reply: Some(reply),
                });
            }
            Err(error) if stopping.load(Ordering::Acquire) && error.interrupted() => {
                // A failed connect never dispatched an HTTP request.
                if matches!(error, CallError::Exchange(_)) {
                    attempts.push(Attempt {
                        key,
                        op,
                        reply: None,
                    });
                }
                break;
            }
            Err(error) => panic!("{key} failed: {error}"),
        }
    }
    attempts
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigkill_during_concurrent_transfers_recovers_to_a_serial_history() {
    const ACCOUNTS: usize = 4;
    const FUNDING: i64 = 50;
    const WORKERS: usize = 8;
    const ROUNDS: usize = 3;
    const ACKS_BEFORE_KILL: usize = 40;
    let (_dir, url) = database();
    let mut server = Server::start(&url, None).await;
    let mut ids = Vec::with_capacity(ACCOUNTS);
    for _ in 0..ACCOUNTS {
        ids.push(create_account(&server.addr).await);
    }
    let accounts = Arc::new(ids);
    let mut history = Vec::new();
    for account in 0..ACCOUNTS {
        let key = format!("fund-{account}");
        let op = Op::Deposit {
            account,
            amount: FUNDING,
        };
        let reply = submit(&server.addr, &accounts, &key, op).await.unwrap();
        assert_eq!(reply.status, 200, "{}", reply.body);
        history.push(Attempt {
            key,
            op,
            reply: Some(reply),
        });
    }
    let deposited = FUNDING * i64::try_from(ACCOUNTS).unwrap();

    let mut unknown_total = 0;
    for round in 0..ROUNDS {
        let acknowledged = Arc::new(AtomicUsize::new(0));
        let stopping = Arc::new(AtomicBool::new(false));
        let mut workers = JoinSet::new();
        for worker in 0..WORKERS {
            workers.spawn(pay_until_killed(
                server.addr.clone(),
                Arc::clone(&accounts),
                format!("r{round}-w{worker}"),
                u64::try_from(round * WORKERS + worker).unwrap(),
                Arc::clone(&acknowledged),
                Arc::clone(&stopping),
            ));
        }
        let traffic = timeout(DEADLINE, async {
            while acknowledged.load(Ordering::Acquire) < ACKS_BEFORE_KILL {
                sleep(Duration::from_millis(2)).await;
            }
        });
        tokio::select! {
            progress = traffic => progress.unwrap_or_else(|_| panic!("round {round} stalled")),
            worker = workers.join_next() => panic!("round {round}: worker stopped before the kill: {worker:?}"),
        }
        stopping.store(true, Ordering::Release);
        server.kill().await;
        let mut unknown = Vec::new();
        while let Some(attempts) = workers.join_next().await {
            for attempt in attempts.unwrap() {
                if attempt.reply.is_none() {
                    unknown.push(history.len());
                }
                history.push(attempt);
            }
        }
        unknown_total += unknown.len();
        server = Server::start(&url, None).await;
        assert_consistent(&url, deposited, &history).await;
        let committed: HashSet<_> = stored_keys(&url).await.into_iter().collect();

        // The same key resolves each unknown: a replay if it committed before the
        // kill, or a new payment if it did not.
        for index in unknown {
            let attempt = &mut history[index];
            let reply = submit(&server.addr, &accounts, &attempt.key, attempt.op)
                .await
                .unwrap();
            assert!(
                matches!(reply.status, 200 | 422),
                "{}: {}",
                attempt.key,
                reply.body
            );
            assert_eq!(
                reply.replayed(),
                committed.contains(&attempt.key),
                "{}",
                attempt.key
            );
            attempt.reply = Some(reply);
        }
        assert_consistent(&url, deposited, &history).await;
    }
    assert!(
        unknown_total > 0,
        "no dispatched transfer lost its reply across {ROUNDS} kills"
    );

    // Run the history through the model in commit order. Every reply the client
    // saw must match the model at that point, so the outcome is the same as running
    // the payments one at a time.
    let order = stored_keys(&url).await;
    assert_eq!(
        order.len(),
        history.len(),
        "each key must be stored exactly once"
    );
    let by_key: HashMap<&str, &Attempt> = history
        .iter()
        .map(|attempt| (attempt.key.as_str(), attempt))
        .collect();
    let mut model = Model {
        balances: vec![0; ACCOUNTS],
    };
    for key in &order {
        let attempt = by_key[key.as_str()];
        let reply = attempt.reply.as_ref().unwrap();
        assert_eq!(summary(reply), model.apply(attempt.op, &accounts), "{key}");
    }
    for (id, expected) in accounts.iter().zip(&model.balances) {
        assert_eq!(balance(&server.addr, id).await, *expected, "wallet {id}");
    }
}

#[cfg(feature = "fault-injection")]
async fn funded_pair(addr: &str) -> (Vec<String>, Attempt) {
    let accounts = vec![create_account(addr).await, create_account(addr).await];
    let op = Op::Deposit {
        account: 0,
        amount: 40,
    };
    let reply = submit(addr, &accounts, "fund", op).await.unwrap();
    assert_eq!(reply.status, 200, "{}", reply.body);
    (
        accounts,
        Attempt {
            key: "fund".to_owned(),
            op,
            reply: Some(reply),
        },
    )
}

#[cfg(feature = "fault-injection")]
async fn verify_checkpoint_crash(phase: &str, committed: bool) {
    let (_dir, url) = database();
    let mut server = Server::start(&url, Some((phase, "payment"))).await;
    let (accounts, funding) = funded_pair(&server.addr).await;
    let payment = Op::Transfer {
        from: 0,
        to: 1,
        amount: 15,
    };
    let (addr, ids) = (server.addr.clone(), accounts.clone());
    let client = tokio::spawn(async move { submit(&addr, &ids, "payment", payment).await });

    server.wait_for_line(&format!("wallet-test: {phase}")).await;
    server.kill().await;
    let error = client.await.unwrap().unwrap_err();
    assert!(
        matches!(error, CallError::Exchange(_)) && error.interrupted(),
        "{error}"
    );

    let server = Server::start(&url, None).await;
    let mut history = vec![
        funding,
        Attempt {
            key: "payment".to_owned(),
            op: payment,
            reply: None,
        },
    ];
    let (expected_keys, expected_balances) = if committed {
        (vec!["fund", "payment"], (25, 15))
    } else {
        (vec!["fund"], (40, 0))
    };
    assert_eq!(stored_keys(&url).await, expected_keys);
    assert_consistent(&url, 40, &history).await;
    assert_eq!(
        (
            balance(&server.addr, &accounts[0]).await,
            balance(&server.addr, &accounts[1]).await
        ),
        expected_balances,
    );

    let retry = submit(&server.addr, &accounts, "payment", payment)
        .await
        .unwrap();
    assert_eq!(retry.status, 200, "{}", retry.body);
    assert_eq!(retry.replayed(), committed);
    assert_eq!(retry.body["from_balance"], 25);
    assert_eq!(retry.body["to_balance"], 15);
    let replay = submit(&server.addr, &accounts, "payment", payment)
        .await
        .unwrap();
    assert!(replay.replayed());
    assert_eq!((replay.status, &replay.body), (retry.status, &retry.body));
    history[1].reply = Some(retry);
    assert_consistent(&url, 40, &history).await;
    assert_eq!(balance(&server.addr, &accounts[0]).await, 25);
    assert_eq!(balance(&server.addr, &accounts[1]).await, 15);
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn checkpoint_before_commit_discards_the_write() {
    verify_checkpoint_crash("before-commit", false).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn checkpoint_after_commit_preserves_the_write_without_a_reply() {
    verify_checkpoint_crash("after-commit", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_lock_held_past_busy_timeout_returns_503_and_retry_applies_once() {
    let (_dir, url) = database();
    let server = Server::start(&url, None).await;
    let accounts = vec![create_account(&server.addr).await];
    let deposit = Op::Deposit {
        account: 0,
        amount: 10,
    };

    // A writer outside the server process holds the SQLite write lock.
    let outside = inspect(&url).await;
    let lock = outside.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let started = Instant::now();
    let busy = submit(&server.addr, &accounts, "locked", deposit)
        .await
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_secs(4),
        "the server gave up before its 5 second busy_timeout"
    );
    assert_eq!(busy.status, 503, "{}", busy.body);
    assert_eq!(busy.body["error"]["code"], "busy");
    assert_eq!(busy.header("retry-after"), Some("1"));
    assert!(!busy.replayed());
    lock.rollback().await.unwrap();
    outside.close().await;
    assert!(
        stored_keys(&url).await.is_empty(),
        "a busy reply stores nothing"
    );

    let retry = submit(&server.addr, &accounts, "locked", deposit)
        .await
        .unwrap();
    assert_eq!(retry.status, 200, "{}", retry.body);
    assert!(!retry.replayed());
    assert_eq!(balance(&server.addr, &accounts[0]).await, 10);
    assert_eq!(stored_keys(&url).await, ["locked"]);
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn checkpoint_client_disconnect_does_not_cancel_the_payment() {
    let (_dir, url) = database();
    let mut server = Server::start(&url, Some(("before-commit", "disconnected"))).await;
    let (accounts, funding) = funded_pair(&server.addr).await;
    let payment = Op::Transfer {
        from: 0,
        to: 1,
        amount: 15,
    };
    let (addr, ids) = (server.addr.clone(), accounts.clone());
    let client = tokio::spawn(async move { submit(&addr, &ids, "disconnected", payment).await });

    // The marker proves that the server received the request before the socket closes.
    server.wait_for_line("wallet-test: before-commit").await;
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());
    server.release_checkpoint();

    // Wait for the abandoned request to commit before a retry can introduce that key.
    timeout(DEADLINE, async {
        while stored_keys(&url).await != ["fund", "disconnected"] {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disconnected payment did not commit");
    let replay = submit(&server.addr, &accounts, "disconnected", payment)
        .await
        .unwrap();
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert!(replay.replayed());
    assert_eq!(replay.body["from_balance"], 25);
    assert_eq!(replay.body["to_balance"], 15);
    assert_consistent(
        &url,
        40,
        &[
            funding,
            Attempt {
                key: "disconnected".to_owned(),
                op: payment,
                reply: Some(replay),
            },
        ],
    )
    .await;
    assert_eq!(balance(&server.addr, &accounts[0]).await, 25);
    assert_eq!(balance(&server.addr, &accounts[1]).await, 15);
}
