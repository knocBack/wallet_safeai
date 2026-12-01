#![forbid(unsafe_code)]

use std::env::{self, VarError};

use anyhow::{Context, Result};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<()> {
    let database_url = match env::var("DATABASE_URL") {
        Ok(url) => url,
        Err(VarError::NotPresent) => "sqlite://wallet.db".to_owned(),
        Err(error) => return Err(error).context("read DATABASE_URL"),
    };
    let pool = wallet::db::connect(&database_url)
        .await
        .context("open wallet database")?;
    let listener = TcpListener::bind("127.0.0.1:3000")
        .await
        .context("bind wallet API to 127.0.0.1:3000")?;
    println!("Wallet API listening on http://{}", listener.local_addr()?);
    axum::serve(listener, wallet::app(pool))
        .await
        .context("serve wallet API")
}
