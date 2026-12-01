# Wallet Sandbox

[![CI](https://github.com/knocBack/wallet_safeai/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/knocBack/wallet_safeai/actions/workflows/ci.yml)

Create wallets, move money in paise, and see how safe retries work. The browser
UI, JSON API, and SQLite database all run locally from one Rust binary.

[Get started](#get-started) · [Try your first payment](#your-first-payment) · [Explore the API](#api) · [Run checks](#run-checks)

## Get started

Install [Git](https://git-scm.com/install/) and stable Rust with
[the official rustup installer](https://rust-lang.org/tools/install/). Rustup
includes Cargo. Python, Node.js, and Make are optional tools for the checks below.

<details>
<summary>Rust installation and build tools</summary>

On macOS or Linux, the [Rust Book](https://doc.rust-lang.org/book/ch01-01-installation.html)
gives this installer command:

```sh
curl --proto '=https' --tlsv1.2 https://sh.rustup.rs -sSf | sh
```

On Windows, run the installer from the Rust site and follow any Visual Studio
C++ Build Tools prompt. On macOS, run `xcode-select --install` if the command
line tools are missing. On Linux, install a C toolchain such as Ubuntu's
`build-essential`. SQLite is bundled and compiled during the first build.

Open a new terminal after installation. Run `rustc --version` and
`cargo --version` to check the installation. This repository selects stable
Rust, rustfmt, and Clippy through [`rust-toolchain.toml`](rust-toolchain.toml).

</details>

```sh
git clone https://github.com/knocBack/wallet_safeai.git
cd wallet_safeai
cargo run --locked
```

Once the terminal prints its listening address, open
[**Wallet Sandbox**](http://127.0.0.1:3000/). Leave the server running while you
use the app. The first build downloads and compiles dependencies.

| Local page | What you can do |
| --- | --- |
| [Wallet](http://127.0.0.1:3000/) | Create accounts, deposit, transfer, and test retries |
| [Swagger UI](http://127.0.0.1:3000/docs) | Explore requests and execute them against your local server |
| [OpenAPI JSON](http://127.0.0.1:3000/openapi.json) | Read or download the API spec |

## Your first payment

1. Click **Create wallet** twice. Both wallets start at 0 paise.
2. On **Wallet 1**, click **Deposit** and enter `100`.
3. Click **Transfer** on Wallet 1, select **Wallet 2**, and send `25`. Their
   balances should now read **75** and **25** paise.
4. In **Last payment**, click **Retry same request**. Look for
   `Idempotent-Replayed: true`. The balances stay at 75 and 25.
5. In **Concurrent burst**, send 1 paise per transfer from Wallet 1 to Wallet 2.
   All 20 transfers should succeed. The card shows **100 paise before and
   after**, and the wallet balances end at **55** and **45** paise.

![Wallet Sandbox showing balances of 55 and 45 paise, a replayed payment, and 20 successful transfers](docs/wallet-preview.png)

The in-app **UI guide** shows these controls. Wallet labels include the first
eight characters of their ID. Match that prefix with **Last payment** even
when wallets are renumbered. The browser tracks up to eight wallet IDs and
shares that list across tabs on the same address. Balances refresh every 1.5
seconds. **Remove from view** takes an ID off this list. The account and
balance stay in SQLite.

If browser storage is unavailable or full, the IDs stay in the current tab.
Copy any IDs you want to keep before closing or reloading it.

## Run checks

| Check | Command | Extra tools |
| --- | --- | --- |
| Start the server | `cargo run --locked` or `make run` | Make is optional |
| Run formatting, Clippy, and Rust tests | `make test` | Make |
| Send 20 parallel transfers from the terminal | `make load` | Make, Python 3, and a running server |
| Run the API collection | `npx --yes newman@6 run postman/wallet.postman_collection.json --bail` | Node.js with npm, and a running server |

Run the load check in a second terminal against a test database. It creates
two new wallets, funds one with 10 paise, and fires twenty 1-paisa transfers.
Expect **10 accepted, 10 refused, and 10 paise before and after**.

> [!TIP]
> Python is only needed for the terminal load check. It uses the standard
> library and needs no pip packages. If your Python 3 executable is named
> `python`, run `make load PYTHON=python`. Without Make, run
> `python3 scripts/load.py`. Without Python, use **Concurrent burst** in the UI.

Use `make load LOAD_URL=http://127.0.0.1:3001` if the server is running on
port 3001. The [Postman collection](postman/wallet.postman_collection.json) also
works in the Postman Collection Runner. Run it in order and set its
`base_url` variable for a different address. It checks the browser pages and
OpenAPI spec, payment replay and refusals, and balance conservation after 20
parallel transfers.

<details>
<summary>Rust checks without Make</summary>

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked
cargo test --locked --features fault-injection --test crash checkpoint
```

</details>

<details>
<summary>Crash and fault coverage</summary>

On Unix, [the crash suite](tests/crash.rs) runs the wallet binary on a
temporary SQLite database and kills it with SIGKILL. The checkpoint tests
enable the test-only `fault-injection` feature.

| Scenario | What the suite verifies |
| --- | --- |
| Crash during concurrent transfers | Integrity, audit chains, conservation, acknowledged outcomes, and safe retries of interrupted requests |
| Kill before or after commit | Uncommitted effects disappear. A committed payment with a lost response replays. |
| External SQLite writer | The API returns `503` with `Retry-After: 1`. The same key succeeds after the lock is released. |
| Client disconnects mid-payment | The server can still commit, and the retry replays. |
| SQLite page limit | `SQLITE_FULL` returns a generic `500` and rolls back the payment. The same key works after the cap is lifted. |

Power loss, OS crashes, and physical disk exhaustion are outside this coverage.

</details>

## API

Swagger's **Try it out** sends live requests to the running server. Start it
with a separate test database before trying write requests. Swagger UI loads
its assets from a CDN. The [OpenAPI file](docs/openapi.json) and the table below
are available offline.

| Method and path | JSON body | Success |
| --- | --- | --- |
| `POST /accounts` | None | `201` with `id` and zero `balance` |
| `GET /accounts/{id}` | None | `200` with `id` and current `balance` |
| `POST /accounts/{id}/deposits` | `{"amount":100}` | `200` with `transaction_id`, `account_id`, and `balance` |
| `POST /transfers` | `{"from":"<source UUID>","to":"<destination UUID>","amount":25}` | `200` with `transaction_id`, `from_balance`, and `to_balance` |

Deposits and transfers take positive integer paise. Send
`Content-Type: application/json` and one `Idempotency-Key` with 1 to 255
printable ASCII characters. Reuse the key and the same request when the result
is unclear. A replay returns the original status and JSON body with
`Idempotent-Replayed: true`. Use a fresh key for a new attempt after a business
refusal. Use the balance endpoint to read current balances after a replay.

Errors have the shape `{"error":{"code":"<code>","message":"..."}}`.

| Status | Codes and behavior |
| --- | --- |
| `400` | `invalid_request` for invalid JSON, fields, amounts, UUIDs, or payment keys |
| `404` | `account_not_found` for an unknown account, or `not_found` for an unknown route |
| `405` | `method_not_allowed`, with the `Allow` header |
| `409` | `idempotency_key_conflict` when a key belongs to a different payment request |
| `422` | `insufficient_funds`, `same_account`, or `balance_overflow` |
| `503` | `busy`, with `Retry-After: 1` |
| `500` | `internal`, with a generic message and the cause logged on the server |

## Local configuration

| Variable | Default | Use |
| --- | --- | --- |
| `DATABASE_URL` | `sqlite://wallet.db` | Choose a separate SQLite file for test or demo data |
| `WALLET_ADDR` | `127.0.0.1:3000` | Change the port if 3000 is already in use |

The server creates `wallet.db` in the working directory by default. To use
a separate file on macOS or Linux, run
`DATABASE_URL=sqlite://demo.db cargo run --locked`. On Windows PowerShell,
set `$env:DATABASE_URL = 'sqlite://demo.db'` before running
`cargo run --locked`.

If port 3000 is busy, use `WALLET_ADDR=127.0.0.1:3001 cargo run --locked`
on macOS or Linux. In PowerShell, set `$env:WALLET_ADDR = '127.0.0.1:3001'`
first. Open the address printed by the server.

The payment engine uses checked integer arithmetic. SQLite takes a write lock
before checking the idempotency key and commits balances, outcomes, and audit
rows together. Limits include one SQLite writer, a shared key namespace,
outcomes that never expire, and no authentication. Keep this demo on loopback.

## Future improvements

- **Shard by account.** Spread writes across shards and preserve atomicity
  when a transfer crosses shard boundaries.
- **Make the SQL layer portable.** Support other SQL databases while
  preserving the transaction and replay guarantees.
- **Issue idempotency keys on the server.** Let clients obtain a key before
  submitting a payment and reuse it if the response is lost.

See the [PRD](docs/PRD.md) for the current guarantees.
