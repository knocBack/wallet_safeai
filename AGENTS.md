# AGENTS.md

Requirements are in `docs/PRD.md`. Read the PRD before every milestone. Don't add scope beyond it.

## Working cycle (one milestone = one branch = one PR)

1. Branch from `main` as `m<N>-<slug>`.
2. Implement only that milestone. Keep commits small and messages imperative.
3. Run locally before pushing: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
4. Push and open a PR with `gh pr create`. In the PR body list what changed, which PRD guarantees it covers, how you verified them, and anything you deferred.
5. Post `@coderabbitai review` as a PR comment. Reviews are manual on repos with fewer than 10 stars.
6. Stop and wait for me. I'll tell you when the review is in. Then read the review with `gh pr view <n> --comments` and `gh api repos/{owner}/{repo}/pulls/<n>/comments`, and for each comment either fix it or reply with a reason.
7. Merge only when CI is green, CodeRabbit has approved or has no open actionable comments, and I say "merge". Squash-merge, then delete the branch.

## Rust conventions

- `#![forbid(unsafe_code)]`. No floats anywhere. Money is `i64` paise.
- Parse, don't validate. The only way to build `AccountId`, `Amount` (> 0), `Balance` (>= 0) and `IdempotencyKey` is through their checked constructors. Handlers parse into these types.
- The engine is plain sync functions over plain structs: no traits, no generics, no async, no IO, no clock, no randomness. It returns data: `Outcome` plus `Effects`.
- Arithmetic uses `checked_add` and `checked_sub`. Overflow is a `Refusal`, never a panic.
- Errors: `thiserror` enums. `Refusal` (business, deterministic, persisted) is a separate type from `AppError` (idempotency conflict, busy, internal). `anyhow` is allowed only in `main.rs`.
- No `unwrap`/`expect` outside tests and startup. Use `#[must_use]` on engine results.
- No repository traits, service structs or DI containers. `SqlitePool` is already `Clone`, so pass it as Axum state with no `Arc<Mutex<_>>`.
- sqlx: runtime `sqlx::query`/`query_as` only, never the `query!` macros (no `DATABASE_URL` at build time).
- Use a lib + bin split so tests can build the router and pool: `src/lib.rs` exposes `app(pool) -> Router` and `db::connect(url)`.
- Modules: `domain.rs` (types), `engine.rs` (pure logic), `db.rs` (schema, pragmas, coordinator), `http.rs` (handlers, error mapping), `main.rs`.
