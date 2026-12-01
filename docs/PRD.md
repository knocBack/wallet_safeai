# Wallet MVP: PRD

A small wallet API in Rust: Axum, Tokio, sqlx and SQLite. Correctness over features. Timebox about 60 min, so the core ships first and the stretches come after.

## 1. API

All bodies are JSON. Amounts are integer paise. Errors look like `{"error":{"code":"<snake_case>","message":"..."}}`.

| Method | Path | Body / headers | Success |
|---|---|---|---|
| POST | `/accounts` | none | 201 `{id, balance: 0}` |
| GET | `/accounts/{id}` | none | 200 `{id, balance}` |
| POST | `/accounts/{id}/deposits` | `Idempotency-Key`; `{amount}` | 200 `{transaction_id, account_id, balance}` |
| POST | `/transfers` | `Idempotency-Key`; `{from, to, amount}` | 200 `{transaction_id, from_balance, to_balance}` |

| Status | code | When | Persisted? |
|---|---|---|---|
| 400 | `invalid_request` | bad JSON, missing or unknown body fields, amount ≤ 0 or not an integer, bad UUID, missing or invalid key (1–255 printable ASCII) | no |
| 404 | `account_not_found` | unknown account | yes (deposit/transfer) |
| 422 | `insufficient_funds`, `same_account`, `balance_overflow` | business refusal | yes |
| 409 | `idempotency_key_conflict` | key reused with different request | no |
| 503 | `busy` + `Retry-After: 1` | busy timeout or pool exhausted | no |
| 500 | `internal` | anything else | no |

- Account IDs are server-generated UUIDv4. A missing ID can never become valid later, so persisting `account_not_found` is safe.
- Replays return the stored outcome with the same status and body, plus the header `Idempotent-Replayed: true`. A replayed success shows the balances from the time of the original request.
- A refusal is final for its key. To retry after funding the account, the client sends a new key.
- Creating an account is not idempotent; a retry just makes an extra empty account.

## 2. Design

```
http.rs  → parse into domain types, call db::*, map Outcome/AppError → HTTP
db.rs    → BEGIN IMMEDIATE · idempotency lookup · load · engine · apply · record · COMMIT
engine.rs→ fn deposit(&State, &Deposit) -> Decision ; fn transfer(&State, &Transfer) -> Decision
domain.rs→ AccountId, Amount, Balance, IdempotencyKey, Refusal, Outcome, Effects
```

- **Engine:** pure and sync. It receives the wallets as `Option<Wallet>`, so every refusal comes from the engine. It also receives `transaction_id` as input (generated in `db.rs`), which keeps it deterministic.
- **Effects** are data: the new balance for each wallet, plus audit rows (`delta`, `before`, `after`). Refusals have no effects.
- **Rule order for transfers:** same account → not found (check `from` before `to`) → overflow on credit → insufficient funds. Check everything, then compute both new balances, and only then emit effects. Nothing is partially applied.

## 3. Schema (`STRICT` tables, created at startup with `IF NOT EXISTS`)

```sql
wallets(id TEXT PK, balance INTEGER NOT NULL CHECK(balance >= 0), created_at TEXT NOT NULL)
transactions(id TEXT PK, idempotency_key TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL CHECK(kind IN ('deposit','transfer')),
  request TEXT NOT NULL,          -- canonical JSON: kind + params, fixed field order
  outcome TEXT NOT NULL,          -- serialized domain Outcome (success or refusal)
  created_at TEXT NOT NULL)
audit(id INTEGER PK, transaction_id TEXT NOT NULL REFERENCES transactions(id),
  wallet_id TEXT NOT NULL REFERENCES wallets(id), delta INTEGER NOT NULL CHECK(delta <> 0),
  balance_before INTEGER NOT NULL CHECK(balance_before >= 0),
  balance_after  INTEGER NOT NULL CHECK(balance_after  >= 0), created_at TEXT NOT NULL)
```

`transactions` has no foreign key to `wallets`, because refusals can name accounts that don't exist. Store the domain `Outcome`, not the HTTP response. The HTTP mapping is deterministic, so a replay gives the same response.

**Connection settings:** `create_if_missing(true)`, `journal_mode=WAL`, `synchronous=FULL`, `busy_timeout=5s`, `foreign_keys=ON`. Pool `max_connections=8`, `acquire_timeout=5s`. `DATABASE_URL` defaults to `sqlite://wallet.db`.

## 4. Transaction lifecycle (deposit and transfer)

1. Run the whole operation in `tokio::spawn`, so a client disconnecting can't cancel it half-way.
2. Acquire a pooled connection and start `BEGIN IMMEDIATE` before checking idempotency.
3. Look up the key:
   - same `request` → return the stored outcome as a replay
   - different `request` → 409
   - in both cases, roll back and return
4. Load the wallets → call the engine → get a `Decision`.
5. Apply the effects. Each `UPDATE` must affect exactly one row; anything else is an internal error. Insert the `transactions` row with the outcome, then insert the audit rows so their foreign key has a parent.
6. Respond only after `COMMIT` succeeds. Map storage errors to 503 or 500 and discard pooled connections after internal transaction errors. If the client cannot tell whether the commit completed, retry with the same key.
7. GET balance is a plain read with no explicit transaction (WAL snapshot).

## 5. Guarantees and the tests that prove them

| Guarantee | Test (level) |
|---|---|
| Transfer works and conserves money | `transfer_success` (HTTP) |
| Insufficient funds refused, balances unchanged | `transfer_insufficient_funds` (HTTP) |
| Engine is deterministic and covers every refusal path, including overflow | engine unit tests |
| Self-transfer refused | engine and HTTP |
| Sequential duplicate is replayed with no double effect | db |
| Concurrent duplicates (N tasks, same key) give exactly one effect | db, multi_thread |
| Conflicting key → 409 | HTTP |
| Concurrent overspend: balance never negative, successes ≤ funds / amount | db, multi_thread |
| Conservation: N random concurrent transfers, sum(balances) = sum(deposits); per wallet, the audit sum matches the balance | db, multi_thread |
| Atomic rollback: a test-only `RAISE(ABORT)` trigger on the audit insert leaves balances and transactions unchanged | db |
| Data survives a restart | reopen the pool on the same file |

Test setup: one temp-file database per test (`tempfile`), never `sqlite::memory:` (each pooled connection would get its own database). Concurrency tests use `#[tokio::test(flavor = "multi_thread")]`.

## 6. Milestones (one PR each, in priority order)

- **M0 Bootstrap:** `cargo` project, `rust-toolchain.toml` (stable, with rustfmt and clippy), `.gitignore` (`target/`, `*.db*`), CI (fmt, clippy, test), `dependabot.yml` (cargo and github-actions, weekly, grouped), `.coderabbit.yaml`, README stub.
- **M1 Domain and engine:** types, engine, unit tests. No IO.
- **M2 DB, coordinator and idempotency:** schema, pragmas, the full lifecycle above including key lookup after `BEGIN IMMEDIATE`, canonical request, replay and conflict. Include rollback, sequential and concurrent duplicate-key tests, concurrent overspend, and a simple concurrent conservation test using N transfers between two wallets in both directions; assert the sum is unchanged and neither balance is negative.
- **M3 HTTP:** router, required `Idempotency-Key`, error mapping, `cargo run`, and the core HTTP tests. Use `Result<Json<T>, JsonRejection>` and `Result<Path<T>, PathRejection>` in handlers and map rejections to the 400 error envelope. **The core is complete here.**
- **M4 Concurrency and docs (post-timebox):** randomized concurrent conservation and audit reconciliation, a restart test, and a final README (run, API, trade-offs, limitations, one improvement).
- **UI and API docs (post-timebox):** serve a single static wallet sandbox at `/` with balance polling, cross-tab wallet tracking, deposits, transfers, same-key retry, and a 20-transfer burst, plus interactive API docs at `/docs` and the spec at `/openapi.json` using the existing payment API.

## 7. Out of scope

Auth, pagination, transaction history API, double-entry, idempotency TTL, metrics, Docker, deployment. Don't add abstractions for any of these.

## 8. Known limitations (for the README)

- Single SQLite writer, so throughput is bounded.
- No auth: idempotency keys are global and anyone can deposit.
- The idempotency table grows without bound.
- A replayed success shows historical balances.
- If a `COMMIT` errors, the outcome is ambiguous to the client. Retrying with the same key resolves it.
- **One improvement:** make double-entry ledger rows the source of truth and derive balances from them. The audit table is already halfway there.
