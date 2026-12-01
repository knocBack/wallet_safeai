#![forbid(unsafe_code)]

use std::env::{self, VarError};

use anyhow::{Context, Result};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<()> {
    let database_url = env_or("DATABASE_URL", "sqlite://wallet.db")?;
    let address = env_or("WALLET_ADDR", "127.0.0.1:3000")?;
    let pool = wallet::db::connect(&database_url)
        .await
        .context("open wallet database")?;
    let listener = TcpListener::bind(&address)
        .await
        .with_context(|| format!("bind wallet API to {address}"))?;
    // Tests that start the binary on port 0 read the bound address from this line.
    println!("Wallet API listening on http://{}", listener.local_addr()?);
    axum::serve(listener, wallet::app(pool))
        .await
        .context("serve wallet API")
}

fn env_or(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error).with_context(|| format!("read {name}")),
    }
}
