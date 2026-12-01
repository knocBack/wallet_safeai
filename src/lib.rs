//! Wallet types, transaction rules, SQLite persistence, and the HTTP API.

#![forbid(unsafe_code)]

pub mod db;
pub mod domain;
pub mod engine;
mod http;

pub use http::app;
