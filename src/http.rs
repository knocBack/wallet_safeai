//! Parses HTTP requests into domain types and maps outcomes to JSON.

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use thiserror::Error;

use crate::db::{self, AppError, OperationResult};
use crate::domain::{
    AccountId, Amount, Balance, Deposit, IdempotencyKey, Outcome, ParseError, Refusal,
    TransactionId, Transfer, Wallet,
};

const IDEMPOTENCY_KEY: &str = "idempotency-key";
const IDEMPOTENT_REPLAYED: &str = "idempotent-replayed";

/// Builds the wallet router with the SQLite pool as shared state.
pub fn app(pool: SqlitePool) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/docs", get(api_docs))
        .route("/openapi.json", get(openapi))
        .route("/accounts", post(create_account))
        .route("/accounts/{id}", get(get_account))
        .route("/accounts/{id}/deposits", post(deposit))
        .route("/transfers", post(transfer))
        .fallback(|| async { ApiError::RouteNotFound })
        .method_not_allowed_fallback(|| async { ApiError::MethodNotAllowed })
        .with_state(pool)
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

async fn api_docs() -> Html<&'static str> {
    Html(include_str!("../docs/api.html"))
}

async fn openapi() -> ([(axum::http::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "application/json")],
        include_str!("../docs/openapi.json"),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DepositBody {
    amount: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferBody {
    from: String,
    to: String,
    amount: i64,
}

#[derive(Serialize)]
struct AccountBody {
    id: AccountId,
    balance: Balance,
}

impl From<Wallet> for AccountBody {
    fn from(wallet: Wallet) -> Self {
        Self {
            id: wallet.id,
            balance: wallet.balance,
        }
    }
}

#[derive(Serialize)]
struct DepositResponse {
    transaction_id: TransactionId,
    account_id: AccountId,
    balance: Balance,
}

#[derive(Serialize)]
struct TransferResponse {
    transaction_id: TransactionId,
    from_balance: Balance,
    to_balance: Balance,
}

async fn create_account(
    State(pool): State<SqlitePool>,
) -> Result<(StatusCode, Json<AccountBody>), ApiError> {
    let wallet = db::create_account(&pool).await?;
    Ok((StatusCode::CREATED, Json(wallet.into())))
}

async fn get_account(
    State(pool): State<SqlitePool>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<AccountBody>, ApiError> {
    let id = account_id(path)?;
    let wallet = db::get_account(&pool, id)
        .await?
        .ok_or(Refusal::AccountNotFound { account_id: id })?;
    Ok(Json(wallet.into()))
}

async fn deposit(
    State(pool): State<SqlitePool>,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    body: Result<Json<DepositBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = idempotency_key(&headers)?;
    let request = Deposit {
        account_id: account_id(path)?,
        amount: Amount::new(json_body(body)?.amount)?,
    };
    Ok(operation_response(db::deposit(&pool, key, request).await?))
}

async fn transfer(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    body: Result<Json<TransferBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = idempotency_key(&headers)?;
    let body = json_body(body)?;
    let request = Transfer {
        from: AccountId::parse(&body.from)?,
        to: AccountId::parse(&body.to)?,
        amount: Amount::new(body.amount)?,
    };
    Ok(operation_response(db::transfer(&pool, key, request).await?))
}

fn account_id(path: Result<Path<String>, PathRejection>) -> Result<AccountId, ApiError> {
    let Path(id) = path.map_err(|_| ApiError::InvalidRequest("invalid account path".into()))?;
    Ok(AccountId::parse(&id)?)
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    let Json(body) = body
        .map_err(|_| ApiError::InvalidRequest("expected a JSON body with valid fields".into()))?;
    Ok(body)
}

fn idempotency_key(headers: &HeaderMap) -> Result<IdempotencyKey, ApiError> {
    let mut values = headers.get_all(IDEMPOTENCY_KEY).iter();
    let value = values
        .next()
        .ok_or_else(|| ApiError::InvalidRequest("Idempotency-Key is required".into()))?;
    if values.next().is_some() {
        return Err(ApiError::InvalidRequest(
            "send exactly one Idempotency-Key header".into(),
        ));
    }
    let value = value
        .to_str()
        .map_err(|_| ParseError::InvalidIdempotencyKey)?;
    Ok(IdempotencyKey::parse(value)?)
}

fn operation_response(result: OperationResult) -> Response {
    let mut response = match result.outcome {
        Outcome::Deposit {
            transaction_id,
            account_id,
            balance,
        } => Json(DepositResponse {
            transaction_id,
            account_id,
            balance,
        })
        .into_response(),
        Outcome::Transfer {
            transaction_id,
            from_balance,
            to_balance,
        } => Json(TransferResponse {
            transaction_id,
            from_balance,
            to_balance,
        })
        .into_response(),
        Outcome::Refused(refusal) => ApiError::from(refusal).into_response(),
    };
    // Replay metadata applies to persisted refusals as well as successful writes.
    if result.replayed {
        response
            .headers_mut()
            .insert(IDEMPOTENT_REPLAYED, HeaderValue::from_static("true"));
    }
    response
}

#[derive(Debug, Error)]
enum ApiError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error(transparent)]
    Database(#[from] AppError),
    #[error("route not found")]
    RouteNotFound,
    #[error("method not allowed")]
    MethodNotAllowed,
}

impl From<ParseError> for ApiError {
    fn from(error: ParseError) -> Self {
        Self::InvalidRequest(error.to_string())
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = match &self {
            Self::InvalidRequest(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
            Self::Refused(Refusal::AccountNotFound { .. }) => {
                (StatusCode::NOT_FOUND, "account_not_found")
            }
            Self::Refused(Refusal::InsufficientFunds) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "insufficient_funds")
            }
            Self::Refused(Refusal::SameAccount) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "same_account")
            }
            Self::Refused(Refusal::BalanceOverflow) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "balance_overflow")
            }
            Self::Database(AppError::IdempotencyKeyConflict) => {
                (StatusCode::CONFLICT, "idempotency_key_conflict")
            }
            Self::Database(AppError::Busy) => (StatusCode::SERVICE_UNAVAILABLE, "busy"),
            Self::Database(AppError::Internal(source)) => {
                eprintln!("internal error: {source:?}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal")
            }
            Self::RouteNotFound => (StatusCode::NOT_FOUND, "not_found"),
            Self::MethodNotAllowed => (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
        };
        let body = ErrorBody {
            error: ErrorDetail {
                code,
                message: self.to_string(),
            },
        };
        let mut response = (status, Json(body)).into_response();
        if matches!(self, Self::Database(AppError::Busy)) {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}
