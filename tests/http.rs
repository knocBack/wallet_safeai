//! Exercises the wallet API through the Axum router and a file-backed SQLite pool.

use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use sqlx::sqlite::SqlitePoolOptions;
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

const KEY: &str = "idempotency-key";
const REPLAYED: &str = "idempotent-replayed";
const UNKNOWN: &str = "550e8400-e29b-41d4-a716-446655440000";

struct TestApp {
    router: Router,
    pool: SqlitePool,
    _dir: TempDir,
}

impl TestApp {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("wallet.db").display());
        let pool = wallet::db::connect(&url).await.unwrap();
        Self {
            router: wallet::app(pool.clone()),
            pool,
            _dir: dir,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        key: Option<&str>,
    ) -> Reply {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(key) = key {
            request = request.header(KEY, key);
        }
        let body = if let Some(body) = body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        send(&self.router, request.body(body).unwrap()).await
    }

    async fn create_account(&self) -> String {
        let reply = self.request(Method::POST, "/accounts", None, None).await;
        assert_eq!(reply.status, StatusCode::CREATED);
        let id = reply.body["id"].as_str().unwrap();
        assert_eq!(Uuid::parse_str(id).unwrap().get_version_num(), 4);
        assert_eq!(reply.body, json!({ "id": id, "balance": 0 }));
        id.to_owned()
    }

    async fn deposit(&self, id: &str, amount: i64, key: &str) -> Reply {
        self.request(
            Method::POST,
            &format!("/accounts/{id}/deposits"),
            Some(json!({"amount": amount})),
            Some(key),
        )
        .await
    }

    async fn transfer(&self, from: &str, to: &str, amount: i64, key: &str) -> Reply {
        self.request(
            Method::POST,
            "/transfers",
            Some(json!({"from": from, "to": to, "amount": amount})),
            Some(key),
        )
        .await
    }

    async fn balance(&self, id: &str) -> i64 {
        let reply = self
            .request(Method::GET, &format!("/accounts/{id}"), None, None)
            .await;
        assert_eq!(reply.status, StatusCode::OK);
        let balance = reply.body["balance"].as_i64().unwrap();
        assert_eq!(reply.body, json!({ "id": id, "balance": balance }));
        balance
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Reply {
    fn assert_error(&self, status: StatusCode, code: &str) {
        assert_eq!(self.status, status, "{}", self.body);
        let message = self.body["error"]["message"].as_str().unwrap();
        assert!(!message.is_empty());
        assert_eq!(
            self.body,
            json!({ "error": { "code": code, "message": message } })
        );
    }

    fn assert_replay_of(&self, original: &Self) {
        assert!(!original.headers.contains_key(REPLAYED));
        assert_eq!(self.headers[REPLAYED], "true");
        assert_eq!(self.status, original.status);
        assert_eq!(self.body, original.body);
    }
}

async fn send(router: &Router, request: Request<Body>) -> Reply {
    let response = router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    assert_eq!(parts.headers[header::CONTENT_TYPE], "application/json");
    let body = to_bytes(body, 4096).await.unwrap();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: serde_json::from_slice(&body).unwrap(),
    }
}

async fn get_document(router: &Router, path: &str, content_type: &str) -> Bytes {
    let request = Request::get(path).body(Body::empty()).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        content_type,
        "{path}"
    );
    to_bytes(response.into_body(), 64 * 1024).await.unwrap()
}

#[tokio::test]
async fn browser_routes_serve_html() {
    let app = TestApp::new().await;
    for (path, title) in [
        ("/", "<title>Wallet Sandbox</title>"),
        ("/docs", "<title>Wallet API docs</title>"),
    ] {
        let page = get_document(&app.router, path, "text/html; charset=utf-8").await;
        assert!(
            std::str::from_utf8(&page).unwrap().contains(title),
            "{path}"
        );
    }
}

#[tokio::test]
async fn openapi_lists_the_wallet_api_paths() {
    let app = TestApp::new().await;
    let body = get_document(&app.router, "/openapi.json", "application/json").await;
    let spec: Value = serde_json::from_slice(&body).unwrap();
    let paths = spec["paths"].as_object().expect("OpenAPI paths object");

    // Match the four operations exercised by the payment flow test.
    let operations = [
        ("/accounts", "post"),
        ("/accounts/{id}", "get"),
        ("/accounts/{id}/deposits", "post"),
        ("/transfers", "post"),
    ];
    assert_eq!(paths.len(), operations.len());
    for (path, method) in operations {
        let operation = paths.get(path).and_then(|entry| entry.get(method));
        assert!(
            operation.is_some_and(Value::is_object),
            "missing {method} {path}"
        );
    }
}

#[tokio::test]
async fn transfer_success() {
    let app = TestApp::new().await;
    let from = app.create_account().await;
    let to = app.create_account().await;
    assert_ne!(from, to);

    let deposit = app.deposit(&from, 40, "fund").await;
    assert_eq!(deposit.status, StatusCode::OK);
    let deposit_id = Uuid::parse_str(deposit.body["transaction_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        deposit.body,
        json!({
            "transaction_id": deposit_id, "account_id": from, "balance": 40,
        })
    );
    app.deposit(&from, 40, "fund")
        .await
        .assert_replay_of(&deposit);

    let transfer = app.transfer(&from, &to, 15, "pay").await;
    assert_eq!(transfer.status, StatusCode::OK);
    let transfer_id = Uuid::parse_str(transfer.body["transaction_id"].as_str().unwrap()).unwrap();
    assert_ne!(transfer_id, deposit_id);
    assert_eq!(
        transfer.body,
        json!({
            "transaction_id": transfer_id, "from_balance": 25, "to_balance": 15,
        })
    );

    // Equivalent UUID text and different JSON formatting still describe the same payment.
    let replay = send(
        &app.router,
        Request::post("/transfers")
            .header(KEY, "pay")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{ "to": "{to}", "amount": 15, "from": "{}" }}"#,
                from.to_uppercase()
            )))
            .unwrap(),
    )
    .await;
    replay.assert_replay_of(&transfer);
    assert_eq!((app.balance(&from).await, app.balance(&to).await), (25, 15));
}

#[tokio::test]
async fn transfer_insufficient_funds() {
    let app = TestApp::new().await;
    let from = app.create_account().await;
    let to = app.create_account().await;
    assert_eq!(app.deposit(&from, 10, "fund").await.status, StatusCode::OK);

    let refused = app.transfer(&from, &to, 15, "pay").await;
    refused.assert_error(StatusCode::UNPROCESSABLE_ENTITY, "insufficient_funds");
    assert_eq!((app.balance(&from).await, app.balance(&to).await), (10, 0));

    assert_eq!(
        app.deposit(&from, 10, "fund-more").await.status,
        StatusCode::OK
    );
    let replay = app.transfer(&from, &to, 15, "pay").await;
    replay.assert_replay_of(&refused);
    assert_eq!((app.balance(&from).await, app.balance(&to).await), (20, 0));
}

#[tokio::test]
async fn self_transfer_and_overflow_return_business_errors() {
    let app = TestApp::new().await;
    let id = app.create_account().await;
    app.transfer(&id, &id, 1, "self")
        .await
        .assert_error(StatusCode::UNPROCESSABLE_ENTITY, "same_account");
    assert_eq!(app.balance(&id).await, 0);

    assert_eq!(
        app.deposit(&id, i64::MAX, "fund").await.status,
        StatusCode::OK
    );
    app.deposit(&id, 1, "overflows")
        .await
        .assert_error(StatusCode::UNPROCESSABLE_ENTITY, "balance_overflow");
    assert_eq!(app.balance(&id).await, i64::MAX);
}

#[tokio::test]
async fn missing_account_is_replayed_only_for_writes() {
    let app = TestApp::new().await;
    let read = app
        .request(Method::GET, &format!("/accounts/{UNKNOWN}"), None, None)
        .await;
    read.assert_error(StatusCode::NOT_FOUND, "account_not_found");
    assert!(!read.headers.contains_key(REPLAYED));

    let original = app.deposit(UNKNOWN, 5, "missing").await;
    original.assert_error(StatusCode::NOT_FOUND, "account_not_found");
    app.deposit(UNKNOWN, 5, "missing")
        .await
        .assert_replay_of(&original);

    let known = app.create_account().await;
    assert_eq!(app.deposit(&known, 10, "fund").await.status, StatusCode::OK);
    for (from, to, key) in [
        (known.as_str(), UNKNOWN, "missing-destination"),
        (UNKNOWN, known.as_str(), "missing-source"),
    ] {
        let original = app.transfer(from, to, 5, key).await;
        original.assert_error(StatusCode::NOT_FOUND, "account_not_found");
        app.transfer(from, to, 5, key)
            .await
            .assert_replay_of(&original);
    }
    assert_eq!(app.balance(&known).await, 10);
}

#[tokio::test]
async fn different_request_with_same_key_returns_conflict() {
    let app = TestApp::new().await;
    let from = app.create_account().await;
    let to = app.create_account().await;
    assert_eq!(
        app.deposit(&from, 40, "shared").await.status,
        StatusCode::OK
    );
    let conflict = app.transfer(&from, &to, 15, "shared").await;
    conflict.assert_error(StatusCode::CONFLICT, "idempotency_key_conflict");
    assert!(!conflict.headers.contains_key(REPLAYED));
    assert_eq!((app.balance(&from).await, app.balance(&to).await), (40, 0));
}

async fn assert_invalid_payment_body(app: &TestApp, path: &str, key: &str, body: String) {
    let request = Request::post(path)
        .header(KEY, key)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    send(&app.router, request)
        .await
        .assert_error(StatusCode::BAD_REQUEST, "invalid_request");
}

#[tokio::test]
async fn invalid_paths_and_payment_bodies_use_the_400_envelope() {
    let app = TestApp::new().await;
    let from = app.create_account().await;
    let to = app.create_account().await;
    let deposit_path = format!("/accounts/{from}/deposits");
    let transfer_fields = format!(r#""from":"{from}","to":"{to}","#);
    let deposit_key = "validation-deposit";
    let transfer_key = "validation-transfer";
    for (path, key, account_fields) in [
        (deposit_path.as_str(), deposit_key, ""),
        ("/transfers", transfer_key, transfer_fields.as_str()),
    ] {
        for body in ["{", "{}"] {
            assert_invalid_payment_body(&app, path, key, body.to_owned()).await;
        }
        for amount in ["1.5", r#""1""#, "9223372036854775808", "0", "-1"] {
            let body = format!(r#"{{{account_fields}"amount":{amount}}}"#);
            assert_invalid_payment_body(&app, path, key, body).await;
        }
        // Supply valid required fields so a 400 can only come from the extra field.
        for extra in [r#""currency":"USD""#, r#""amont":5"#] {
            let body = format!(r#"{{{account_fields}"amount":1,{extra}}}"#);
            assert_invalid_payment_body(&app, path, key, body).await;
        }
    }
    app.request(
        Method::POST,
        "/transfers",
        Some(json!({"from": from, "to": to})),
        Some(transfer_key),
    )
    .await
    .assert_error(StatusCode::BAD_REQUEST, "invalid_request");

    let no_content_type = Request::post(&deposit_path)
        .header(KEY, deposit_key)
        .body(Body::from(r#"{"amount":1}"#))
        .unwrap();
    send(&app.router, no_content_type)
        .await
        .assert_error(StatusCode::BAD_REQUEST, "invalid_request");

    // An invalid UTF-8 segment exercises PathRejection before UUID parsing.
    for path in ["/accounts/%FF", "/accounts/not-a-uuid"] {
        app.request(Method::GET, path, None, None)
            .await
            .assert_error(StatusCode::BAD_REQUEST, "invalid_request");
        app.request(
            Method::POST,
            &format!("{path}/deposits"),
            Some(json!({"amount": 1})),
            Some(deposit_key),
        )
        .await
        .assert_error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    for (source, destination) in [("bad-uuid", to.as_str()), (from.as_str(), "bad-uuid")] {
        app.transfer(source, destination, 1, transfer_key)
            .await
            .assert_error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    assert_eq!((app.balance(&from).await, app.balance(&to).await), (0, 0));
    let corrected = app.deposit(&from, 1, deposit_key).await;
    assert_eq!(corrected.status, StatusCode::OK);
    assert!(!corrected.headers.contains_key(REPLAYED));
    let corrected = app.transfer(&from, &to, 1, transfer_key).await;
    assert_eq!(corrected.status, StatusCode::OK);
    assert!(!corrected.headers.contains_key(REPLAYED));
    assert_eq!((app.balance(&from).await, app.balance(&to).await), (0, 1));
}

#[tokio::test]
async fn payment_routes_require_a_single_valid_idempotency_key() {
    let app = TestApp::new().await;
    let id = app.create_account().await;
    let path = format!("/accounts/{id}/deposits");
    let too_long = "x".repeat(256);
    for key in [None, Some(""), Some(too_long.as_str())] {
        app.request(Method::POST, &path, Some(json!({"amount": 1})), key)
            .await
            .assert_error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let duplicate = Request::post(&path)
        .header(KEY, "first")
        .header(KEY, "second")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"amount":1}"#))
        .unwrap();
    send(&app.router, duplicate)
        .await
        .assert_error(StatusCode::BAD_REQUEST, "invalid_request");
    let non_ascii = Request::post(&path)
        .header(KEY, HeaderValue::from_bytes(b"\xff").unwrap())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"amount":1}"#))
        .unwrap();
    send(&app.router, non_ascii)
        .await
        .assert_error(StatusCode::BAD_REQUEST, "invalid_request");
    app.request(
        Method::POST,
        "/transfers",
        Some(json!({"from": id, "to": UNKNOWN, "amount": 1})),
        None,
    )
    .await
    .assert_error(StatusCode::BAD_REQUEST, "invalid_request");
    assert_eq!(app.balance(&id).await, 0);
}

#[tokio::test]
async fn busy_response_sends_retry_after_and_does_not_reserve_the_key() {
    let app = TestApp::new().await;
    let id = app.create_account().await;
    // Hold the only connection in a short-timeout pool to make exhaustion predictable.
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(100))
        .connect_with((*app.pool.connect_options()).clone())
        .await
        .unwrap();
    let held = pool.acquire().await.unwrap();
    let router = wallet::app(pool);
    let request = Request::post(format!("/accounts/{id}/deposits"))
        .header(KEY, "busy")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"amount":1}"#))
        .unwrap();
    let busy = send(&router, request).await;
    busy.assert_error(StatusCode::SERVICE_UNAVAILABLE, "busy");
    assert_eq!(busy.headers[header::RETRY_AFTER], "1");
    assert!(!busy.headers.contains_key(REPLAYED));

    drop(held);
    let retried = app.deposit(&id, 1, "busy").await;
    assert_eq!(retried.status, StatusCode::OK);
    assert!(!retried.headers.contains_key(REPLAYED));
}

#[tokio::test]
async fn internal_errors_hide_database_details() {
    let app = TestApp::new().await;
    let id = app.create_account().await;
    app.pool.close().await;
    let reply = app
        .request(Method::GET, &format!("/accounts/{id}"), None, None)
        .await;
    reply.assert_error(StatusCode::INTERNAL_SERVER_ERROR, "internal");
    assert_eq!(reply.body["error"]["message"], "internal error");
}

#[tokio::test]
async fn disk_full_returns_500_without_partial_state_and_retry_applies_once() {
    use wallet::db::{self, AppError};
    use wallet::domain::{AccountId, Amount, IdempotencyKey, Transfer};

    const FUNDS: i64 = 1_000_000;
    let app = TestApp::new().await;
    let from = app.create_account().await;
    let to = app.create_account().await;
    assert_eq!(
        app.deposit(&from, FUNDS, "fund").await.status,
        StatusCode::OK
    );

    // Cap this connection at the current page count to inject SQLITE_FULL.
    let (pages,): (i64,) = sqlx::query_as("PRAGMA page_count")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    let options = (*app.pool.connect_options())
        .clone()
        .pragma("max_page_count", pages.to_string());
    let limited = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let limit: (i64,) = sqlx::query_as("PRAGMA max_page_count")
        .fetch_one(&limited)
        .await
        .unwrap();
    assert_eq!(limit, (pages,));
    let full_disk = wallet::app(limited.clone());
    let transfer = |key: &str| {
        Request::post("/transfers")
            .header(KEY, key)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"from": from, "to": to, "amount": 1}).to_string(),
            ))
            .unwrap()
    };
    let mut paid = 0;
    let failed_key = loop {
        assert!(paid < 1_000, "the page limit was never reached");
        let key = format!("full-{paid}");
        let reply = send(&full_disk, transfer(&key)).await;
        if reply.status == StatusCode::INTERNAL_SERVER_ERROR {
            reply.assert_error(StatusCode::INTERNAL_SERVER_ERROR, "internal");
            break key;
        }
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        paid += 1;
    };

    // The generic HTTP 500 hides the cause. Confirm the same write hits SQLITE_FULL.
    let error = db::transfer(
        &limited,
        IdempotencyKey::parse(&failed_key).unwrap(),
        Transfer {
            from: AccountId::parse(&from).unwrap(),
            to: AccountId::parse(&to).unwrap(),
            amount: Amount::new(1).unwrap(),
        },
    )
    .await
    .unwrap_err();
    let AppError::Internal(source) = error else {
        panic!("expected a storage error, got {error:?}");
    };
    let code = source
        .downcast_ref::<sqlx::Error>()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|error| error.code());
    assert_eq!(
        code.as_deref(),
        Some("13"),
        "expected SQLITE_FULL, got {source:?}"
    );
    // The failed transfer left no balance change, transaction, or audit row behind.
    assert_eq!(
        (app.balance(&from).await, app.balance(&to).await),
        (FUNDS - paid, paid)
    );
    let (transactions, audit, failed): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM transactions), (SELECT count(*) FROM audit),
                (SELECT count(*) FROM transactions WHERE idempotency_key = ?)",
    )
    .bind(&failed_key)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!((transactions, audit, failed), (1 + paid, 1 + 2 * paid, 0));
    let mismatched: (i64,) = sqlx::query_as(
        "SELECT count(*) FROM wallets WHERE balance <>
         (SELECT COALESCE(SUM(delta), 0) FROM audit WHERE wallet_id = wallets.id)",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(mismatched, (0,));

    // Lift the cap on the replacement connection and retry through the same router.
    let relaxed_limit = format!("PRAGMA max_page_count = {}", pages + 100);
    let limit: (i64,) = sqlx::query_as(&relaxed_limit)
        .fetch_one(&limited)
        .await
        .unwrap();
    assert_eq!(limit, (pages + 100,));
    let retry = send(&full_disk, transfer(&failed_key)).await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.body);
    assert!(!retry.headers.contains_key(REPLAYED));
    send(&full_disk, transfer(&failed_key))
        .await
        .assert_replay_of(&retry);
    assert_eq!(
        (app.balance(&from).await, app.balance(&to).await),
        (FUNDS - paid - 1, paid + 1)
    );
}

#[tokio::test]
async fn router_errors_use_the_json_envelope() {
    let app = TestApp::new().await;
    app.request(Method::GET, "/unknown-route", None, None)
        .await
        .assert_error(StatusCode::NOT_FOUND, "not_found");
    let wrong_method = app.request(Method::GET, "/transfers", None, None).await;
    wrong_method.assert_error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    assert_eq!(wrong_method.headers[header::ALLOW], "POST");
}
