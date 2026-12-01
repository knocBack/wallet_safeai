# Wallet

A local wallet API built with Rust, Axum, and SQLite. It creates accounts, reads
balances, and moves money in integer paise. Deposits and transfers support safe
retries with idempotency keys.

## Quick start

Install stable Rust and Cargo with [rustup](https://rust-lang.org/tools/install/).
On macOS or Linux, the [Rust Book installation guide](https://doc.rust-lang.org/book/ch01-01-installation.html)
uses this command:

```sh
curl --proto '=https' --tlsv1.2 https://sh.rustup.rs -sSf | sh
```

Open a new terminal after installing. On Windows, use the rustup installer and
follow its Visual Studio C++ Build Tools prompt. On macOS, run
`xcode-select --install` if the command line tools are missing. On Linux, use a
C toolchain such as Ubuntu's `build-essential`.

```sh
rustc --version
cargo --version
git clone https://github.com/knocBack/wallet_safeai.git
cd wallet_safeai
cargo run --locked
```

The repository selects stable Rust, rustfmt, and Clippy in
[`rust-toolchain.toml`](rust-toolchain.toml). Open the wallet at
[http://127.0.0.1:3000](http://127.0.0.1:3000). The server creates `wallet.db` in
the working directory by default. Set `DATABASE_URL` to use another SQLite file
or `WALLET_ADDR` to change the listen address.

Create two wallets, deposit into one, and transfer to the other. Use **Retry
same request** to send the last deposit or transfer with its original key and
see whether the server replayed it. Use **Concurrent burst** to send 20 transfers
with separate keys and compare the combined balance before and after. The
in-app **UI guide** walks through these steps.

The browser tracks up to eight wallet IDs in local storage and shares the list
with tabs on the same origin. Balances come from the API every 1.5 seconds.
Removing a wallet from view removes its ID from this browser's list. The
account and its money remain in SQLite.

On systems with Make, these shortcuts are available:

```sh
make run
make test
make load
```

`make load` needs Python 3 and a running server. It creates two test wallets,
funds one for ten transfers, and sends twenty in parallel. It checks that ten
succeed, ten are refused, and the total stays at ten paise. Use a test database.
Set `LOAD_URL` to check a different address.

## API

Open [interactive API docs](http://127.0.0.1:3000/docs) to try the endpoints on
a test database. The page uses Swagger UI assets from a CDN. The
[OpenAPI JSON](http://127.0.0.1:3000/openapi.json) and this endpoint table are
available without those assets.

| Method and path | JSON body | Success |
| --- | --- | --- |
| `POST /accounts` | None | `201` with `id` and zero `balance` |
| `GET /accounts/{id}` | None | `200` with `id` and current `balance` |
| `POST /accounts/{id}/deposits` | `{"amount":100}` | `200` with `transaction_id`, `account_id`, and `balance` |
| `POST /transfers` | `{"from":"<source UUID>","to":"<destination UUID>","amount":25}` | `200` with `transaction_id`, `from_balance`, and `to_balance` |

For deposits and transfers, send `Content-Type: application/json` and an
`Idempotency-Key` of 1 to 255 printable ASCII characters. Amounts must be
positive integers. Account creation generates a fresh UUIDv4 on every call.

Reusing a payment key with the same request returns the original status and JSON
body with `Idempotent-Replayed: true`. Replayed balances describe the original
payment. Use `GET /accounts/{id}` for the latest balance. Business refusals are
final for a key. After funding an account, use a new key to try a refused payment
again. If a response fails around commit and the outcome is unclear, resend the
same request with the same key.

Errors have the shape `{"error":{"code":"<code>","message":"..."}}`.

| Status | Codes and behavior |
| --- | --- |
| `400` | `invalid_request` for malformed input, missing or unknown JSON fields, or an invalid key |
| `404` | `account_not_found` for an unknown account, or `not_found` for an unknown route |
| `405` | `method_not_allowed`, with the `Allow` header |
| `409` | `idempotency_key_conflict` when a key is reused with a different payment request |
| `422` | `insufficient_funds`, `same_account`, or `balance_overflow` |
| `503` | `busy`, with `Retry-After: 1` |
| `500` | `internal`, with a generic message and the cause logged on the server |

## Test

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --features fault-injection --test crash checkpoint
```

The test suite checks the domain rules, SQLite transactions, and HTTP contract.
It includes concurrent duplicate requests, overspending, rollback, randomized
conservation with audit reconciliation, and reopening the database file.

### Crash and fault tests

`tests/crash.rs` starts the real binary on a temporary SQLite file and an ephemeral
loopback port. On Unix, SIGKILL stops the server without running shutdown code.

| Scenario | What the tests check |
| --- | --- |
| Kill during concurrent transfers | Each of three recoveries checks database integrity, audit chains, conservation, and acknowledged payments. Retries resolve interrupted requests. A serial model reproduces the replies and final balances in stored write order. |
| Kill before `COMMIT` | No payment effects survive. Retrying applies the payment once. |
| Kill after `COMMIT`, before a reply | The payment survives. Retrying the same key returns the committed outcome. |
| External SQLite writer | A lock held past the busy timeout returns `503` with `Retry-After: 1`. A retry succeeds after the lock is released. |
| Disconnect during a payment | The client closes its socket after the server accepts the request. The payment still commits and a retry replays it. |
| SQLite page limit | `tests/http.rs` verifies `SQLITE_FULL`, a generic `500`, atomic rollback, and a successful retry once the cap is removed. |

The `fault-injection` feature enables the three checkpoint tests. Their child
processes pause a selected key at an explicit checkpoint. The parent kills the
child or releases it through stdin. Regular builds omit these hooks.

The tests cover process crashes and SQLite page exhaustion. Power loss, OS
crashes, and physical disk exhaustion are outside their scope.

Import the [Wallet API Postman collection](postman/wallet.postman_collection.json)
and run the whole collection in order with the Collection Runner. It creates two
accounts per run and checks payments, retries, refusals, and final balances.
Use a test database. The collection writes transactions and audit rows.

With the API running, you can also run the collection from the terminal:

```sh
npx --yes newman@6 run postman/wallet.postman_collection.json --bail
```

Set the collection's `base_url` variable if the API is running elsewhere.

## Design and limitations

The engine calculates outcomes and balance changes using checked integer
arithmetic. SQLite acquires the writer lock before looking up the key and commits
balances, the outcome, and audit rows together. WAL lets reads proceed during a
write. SQLite still has a single writer, which bounds write throughput.

This API has no authentication. Anyone who can reach it can submit requests,
and idempotency keys share one namespace. Stored requests and outcomes have no
expiry, so the database grows as payments accumulate.

A next improvement is a double-entry ledger. Store paired entries as the source
of truth and derive balances from them. The current audit rows record balance
changes alongside the wallet balances.

See the [PRD](docs/PRD.md) for the full transaction lifecycle and guarantees.
