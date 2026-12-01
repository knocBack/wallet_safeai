//! Validated types for wallet balances, requests, and transaction decisions.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// A wallet identifier stored as a UUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountId(Uuid);

impl AccountId {
    /// Parses a UUID and rejects malformed IDs.
    pub fn parse(value: &str) -> Result<Self, ParseError> {
        Uuid::parse_str(value)
            .map(Self)
            .map_err(|_| ParseError::InvalidAccountId)
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl TryFrom<String> for AccountId {
    type Error = ParseError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<AccountId> for String {
    fn from(id: AccountId) -> Self {
        id.to_string()
    }
}

/// A strictly positive amount in paise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Amount(i64);

impl Amount {
    /// Rejects zero and negative amounts.
    pub fn new(paise: i64) -> Result<Self, ParseError> {
        if paise <= 0 {
            return Err(ParseError::NonPositiveAmount);
        }
        Ok(Self(paise))
    }

    pub fn paise(self) -> i64 {
        self.0
    }
}

/// A nonnegative balance in paise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "i64", into = "i64")]
pub struct Balance(i64);

impl Balance {
    /// Accepts zero and rejects negative balances.
    pub fn new(paise: i64) -> Result<Self, ParseError> {
        if paise < 0 {
            return Err(ParseError::NegativeBalance);
        }
        Ok(Self(paise))
    }

    pub fn paise(self) -> i64 {
        self.0
    }
}

impl TryFrom<i64> for Balance {
    type Error = ParseError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<Balance> for i64 {
    fn from(balance: Balance) -> Self {
        balance.paise()
    }
}

/// A case-sensitive key in the shared namespace for deposits and transfers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    /// Accepts 1 to 255 printable ASCII bytes and preserves them as supplied.
    pub fn parse(value: &str) -> Result<Self, ParseError> {
        if !(1..=255).contains(&value.len())
            || !value.bytes().all(|byte| (b' '..=b'~').contains(&byte))
        {
            return Err(ParseError::InvalidIdempotencyKey);
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An invalid input to a domain constructor.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("account ID must be a UUID")]
    InvalidAccountId,
    #[error("amount must be positive")]
    NonPositiveAmount,
    #[error("balance must be nonnegative")]
    NegativeBalance,
    #[error("idempotency key must contain 1 to 255 printable ASCII characters")]
    InvalidIdempotencyKey,
}

/// The caller-supplied ID for a transaction decision.
pub type TransactionId = Uuid;

/// A wallet's identity and current balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wallet {
    pub id: AccountId,
    pub balance: Balance,
}

/// A credit to one wallet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Deposit {
    pub account_id: AccountId,
    pub amount: Amount,
}

/// A debit from one wallet and an equal credit to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Transfer {
    pub from: AccountId,
    pub to: AccountId,
    pub amount: Amount,
}

/// A business rule prevented the operation from moving money.
#[derive(Debug, Error, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    #[error("account {account_id} not found")]
    AccountNotFound { account_id: AccountId },
    #[error("insufficient funds")]
    InsufficientFunds,
    #[error("source and destination must be different accounts")]
    SameAccount,
    #[error("balance overflow")]
    BalanceOverflow,
}

/// A result stored for replay, with success balances from the original operation.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Deposit {
        transaction_id: TransactionId,
        account_id: AccountId,
        balance: Balance,
    },
    Transfer {
        transaction_id: TransactionId,
        from_balance: Balance,
        to_balance: Balance,
    },
    Refused(Refusal),
}

/// One wallet update and its corresponding audit entry.
#[derive(Debug, PartialEq, Eq)]
pub struct BalanceChange {
    pub account_id: AccountId,
    /// Positive for a credit and negative for a debit, in paise.
    pub delta: i64,
    pub before: Balance,
    pub after: Balance,
}

/// Balance changes to apply atomically. A refusal leaves this empty.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Effects {
    pub balance_changes: Vec<BalanceChange>,
}

/// The engine's outcome and the changes needed to apply it.
#[derive(Debug, PartialEq, Eq)]
pub struct Decision {
    pub outcome: Outcome,
    pub effects: Effects,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_id_parses_and_formats_a_uuid() {
        let id = AccountId::parse("550E8400-E29B-41D4-A716-446655440000").unwrap();
        assert_eq!(id.to_string(), "550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(
            AccountId::parse("invalid"),
            Err(ParseError::InvalidAccountId)
        );
    }

    #[test]
    fn money_constructors_enforce_their_ranges() {
        assert_eq!(Amount::new(-1), Err(ParseError::NonPositiveAmount));
        assert_eq!(Amount::new(0), Err(ParseError::NonPositiveAmount));
        assert_eq!(Amount::new(1).unwrap().paise(), 1);
        assert_eq!(Amount::new(i64::MAX).unwrap().paise(), i64::MAX);

        assert_eq!(Balance::new(-1), Err(ParseError::NegativeBalance));
        assert_eq!(Balance::new(0).unwrap().paise(), 0);
        assert_eq!(Balance::new(i64::MAX).unwrap().paise(), i64::MAX);
    }

    #[test]
    fn idempotency_key_accepts_only_printable_ascii_in_range() {
        let longest = "~".repeat(255);
        for valid in ["!", " a ", longest.as_str()] {
            assert_eq!(IdempotencyKey::parse(valid).unwrap().as_str(), valid);
        }

        let too_long = "a".repeat(256);
        for invalid in ["", "a\n", "a\u{7f}", "é", too_long.as_str()] {
            assert_eq!(
                IdempotencyKey::parse(invalid),
                Err(ParseError::InvalidIdempotencyKey)
            );
        }
    }
}
