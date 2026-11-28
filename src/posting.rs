//! Account selection and amounts for vendor expense postings, in USD cents.
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Account {
    Expense,
    Accrued,
    Payable,
}

impl Account {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expense => "expense",
            Self::Accrued => "accrued",
            Self::Payable => "payable",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Posting {
    pub debit: Account,
    pub credit: Account,
    pub cents: i64,
}

impl Posting {
    fn new(debit: Account, credit: Account, cents: i64) -> Self {
        Self {
            debit,
            credit,
            cents,
        }
    }

    pub fn accrual(cents: i64) -> Self {
        Self::new(Account::Expense, Account::Accrued, cents)
    }

    pub fn revise_estimate(previous: i64, revised: i64) -> Option<Self> {
        match revised.cmp(&previous) {
            Ordering::Greater => Some(Self::accrual(revised - previous)),
            Ordering::Less => Some(Self::new(
                Account::Accrued,
                Account::Expense,
                previous - revised,
            )),
            Ordering::Equal => None,
        }
    }

    pub fn approve_invoice(estimate: i64, actual: i64) -> impl Iterator<Item = Self> {
        let covered = estimate.min(actual);
        let reclassify =
            (covered > 0).then(|| Self::new(Account::Accrued, Account::Payable, covered));
        let variance = match actual.cmp(&estimate) {
            Ordering::Greater => Some(Self::new(
                Account::Expense,
                Account::Payable,
                actual - estimate,
            )),
            Ordering::Less => Some(Self::new(
                Account::Accrued,
                Account::Expense,
                estimate - actual,
            )),
            Ordering::Equal => None,
        };
        [reclassify, variance].into_iter().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::Account::{Accrued, Expense, Payable};
    use super::Posting;

    #[test]
    fn an_invoice_moves_the_covered_accrual_to_payables_and_posts_only_the_variance() {
        for (actual, expected) in [
            (0, vec![(Accrued, Expense, 100)]),
            (80, vec![(Accrued, Payable, 80), (Accrued, Expense, 20)]),
            (100, vec![(Accrued, Payable, 100)]),
            (125, vec![(Accrued, Payable, 100), (Expense, Payable, 25)]),
        ] {
            let lines: Vec<_> = Posting::approve_invoice(100, actual)
                .map(|line| (line.debit, line.credit, line.cents))
                .collect();
            assert_eq!(lines, expected, "invoice amount {actual}");
        }
    }
}
