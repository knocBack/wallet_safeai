//! Computes transaction decisions from wallet snapshots without I/O.

use crate::domain::{
    Balance, BalanceChange, Decision, Deposit, Effects, Outcome, Refusal, TransactionId, Transfer,
    Wallet,
};

/// Computes a credit and its audit data. A missing wallet or overflow yields a refusal.
#[must_use]
pub fn deposit(
    wallet: Option<&Wallet>,
    request: &Deposit,
    transaction_id: TransactionId,
) -> Decision {
    let Some(wallet) = wallet.filter(|wallet| wallet.id == request.account_id) else {
        return refused(Refusal::AccountNotFound {
            account_id: request.account_id,
        });
    };

    let delta = request.amount.paise();
    let Ok(balance) = credit(wallet.balance, delta) else {
        return refused(Refusal::BalanceOverflow);
    };

    Decision {
        outcome: Outcome::Deposit {
            transaction_id,
            account_id: wallet.id,
            balance,
        },
        effects: Effects {
            balance_changes: vec![balance_change(wallet, delta, balance)],
        },
    }
}

/// Computes both sides of a transfer and their audit data.
///
/// Refusal order is same account, missing source, missing destination, credit overflow,
/// then insufficient funds.
#[must_use]
pub fn transfer(
    from: Option<&Wallet>,
    to: Option<&Wallet>,
    request: &Transfer,
    transaction_id: TransactionId,
) -> Decision {
    if request.from == request.to {
        return refused(Refusal::SameAccount);
    }
    let Some(from) = from.filter(|wallet| wallet.id == request.from) else {
        return refused(Refusal::AccountNotFound {
            account_id: request.from,
        });
    };
    let Some(to) = to.filter(|wallet| wallet.id == request.to) else {
        return refused(Refusal::AccountNotFound {
            account_id: request.to,
        });
    };

    let amount = request.amount.paise();
    let Ok(to_balance) = credit(to.balance, amount) else {
        return refused(Refusal::BalanceOverflow);
    };
    let Some(remaining) = from.balance.paise().checked_sub(amount) else {
        return refused(Refusal::BalanceOverflow);
    };
    let Ok(from_balance) = Balance::new(remaining) else {
        return refused(Refusal::InsufficientFunds);
    };
    let Some(debit_delta) = 0_i64.checked_sub(amount) else {
        return refused(Refusal::BalanceOverflow);
    };

    Decision {
        outcome: Outcome::Transfer {
            transaction_id,
            from_balance,
            to_balance,
        },
        effects: Effects {
            balance_changes: vec![
                balance_change(from, debit_delta, from_balance),
                balance_change(to, amount, to_balance),
            ],
        },
    }
}

fn credit(balance: Balance, amount: i64) -> Result<Balance, Refusal> {
    let paise = balance
        .paise()
        .checked_add(amount)
        .ok_or(Refusal::BalanceOverflow)?;
    Balance::new(paise).map_err(|_| Refusal::BalanceOverflow)
}

fn balance_change(wallet: &Wallet, delta: i64, after: Balance) -> BalanceChange {
    BalanceChange {
        account_id: wallet.id,
        delta,
        before: wallet.balance,
        after,
    }
}

fn refused(reason: Refusal) -> Decision {
    Decision {
        outcome: Outcome::Refused(reason),
        effects: Effects::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AccountId, Amount};

    const SOURCE: &str = "550e8400-e29b-41d4-a716-446655440001";
    const DESTINATION: &str = "550e8400-e29b-41d4-a716-446655440002";
    const TRANSACTION_ID: TransactionId = TransactionId::from_u128(3);

    fn wallet(id: &str, paise: i64) -> Wallet {
        Wallet {
            id: AccountId::parse(id).unwrap(),
            balance: Balance::new(paise).unwrap(),
        }
    }

    fn assert_refused(decision: Decision, reason: Refusal) {
        assert_eq!(decision.outcome, Outcome::Refused(reason));
        assert!(decision.effects.balance_changes.is_empty());
    }

    #[test]
    fn deposit_credits_the_wallet_and_describes_the_audit_entry() {
        let wallet = wallet(SOURCE, 1);
        let request = Deposit {
            account_id: wallet.id,
            amount: Amount::new(i64::MAX - 1).unwrap(),
        };

        let decision = deposit(Some(&wallet), &request, TRANSACTION_ID);
        let balance = Balance::new(i64::MAX).unwrap();
        assert_eq!(
            decision.outcome,
            Outcome::Deposit {
                transaction_id: TRANSACTION_ID,
                account_id: wallet.id,
                balance,
            }
        );
        assert_eq!(
            decision.effects.balance_changes,
            [BalanceChange {
                account_id: wallet.id,
                delta: i64::MAX - 1,
                before: Balance::new(1).unwrap(),
                after: balance,
            }]
        );
        assert_eq!(decision, deposit(Some(&wallet), &request, TRANSACTION_ID));
    }

    #[test]
    fn deposit_refuses_missing_wallet_and_overflow() {
        let wallet = wallet(SOURCE, i64::MAX);
        let request = Deposit {
            account_id: wallet.id,
            amount: Amount::new(1).unwrap(),
        };

        assert_refused(
            deposit(None, &request, TRANSACTION_ID),
            Refusal::AccountNotFound {
                account_id: request.account_id,
            },
        );
        assert_refused(
            deposit(Some(&wallet), &request, TRANSACTION_ID),
            Refusal::BalanceOverflow,
        );
    }

    #[test]
    fn transfer_can_spend_the_full_balance_and_conserves_money() {
        let from = wallet(SOURCE, 100);
        let to = wallet(DESTINATION, 20);
        let request = Transfer {
            from: from.id,
            to: to.id,
            amount: Amount::new(100).unwrap(),
        };

        let decision = transfer(Some(&from), Some(&to), &request, TRANSACTION_ID);
        let from_balance = Balance::new(0).unwrap();
        let to_balance = Balance::new(120).unwrap();
        assert_eq!(
            decision.outcome,
            Outcome::Transfer {
                transaction_id: TRANSACTION_ID,
                from_balance,
                to_balance,
            }
        );
        assert_eq!(
            decision.effects.balance_changes,
            [
                BalanceChange {
                    account_id: from.id,
                    delta: -100,
                    before: from.balance,
                    after: from_balance,
                },
                BalanceChange {
                    account_id: to.id,
                    delta: 100,
                    before: to.balance,
                    after: to_balance,
                },
            ]
        );
        assert_eq!(
            decision,
            transfer(Some(&from), Some(&to), &request, TRANSACTION_ID)
        );
    }

    #[test]
    fn transfer_checks_same_account_before_missing_accounts_and_source_first() {
        let from = wallet(SOURCE, 0);
        let request = Transfer {
            from: from.id,
            to: AccountId::parse(DESTINATION).unwrap(),
            amount: Amount::new(1).unwrap(),
        };
        let same_account = Transfer {
            to: request.from,
            ..request
        };

        // Both wallets are absent, so either rule could reject the self-transfer.
        assert_refused(
            transfer(None, None, &same_account, TRANSACTION_ID),
            Refusal::SameAccount,
        );
        assert_refused(
            transfer(None, None, &request, TRANSACTION_ID),
            Refusal::AccountNotFound {
                account_id: request.from,
            },
        );
        assert_refused(
            transfer(Some(&from), None, &request, TRANSACTION_ID),
            Refusal::AccountNotFound {
                account_id: request.to,
            },
        );
    }

    #[test]
    fn transfer_checks_credit_overflow_before_insufficient_funds() {
        let from = wallet(SOURCE, 5);
        let full = wallet(DESTINATION, i64::MAX);
        let empty = wallet(DESTINATION, 0);
        let request = Transfer {
            from: from.id,
            to: full.id,
            amount: Amount::new(6).unwrap(),
        };

        // The source is short in both cases. Only the full destination can overflow.
        assert_refused(
            transfer(Some(&from), Some(&full), &request, TRANSACTION_ID),
            Refusal::BalanceOverflow,
        );
        assert_refused(
            transfer(Some(&from), Some(&empty), &request, TRANSACTION_ID),
            Refusal::InsufficientFunds,
        );
    }
}
