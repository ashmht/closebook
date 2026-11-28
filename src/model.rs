use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

use crate::Error;

/// A validated calendar month with a canonical wire representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Month(NaiveDate);

impl TryFrom<String> for Month {
    type Error = Error;
    fn try_from(value: String) -> Result<Self, Error> {
        let date = NaiveDate::parse_from_str(&format!("{value}-01"), "%Y-%m-%d")
            .map_err(|_| Error::Invalid("month must be YYYY-MM"))?;
        let month = Self(date);
        if !(1..=9999).contains(&date.year()) || month.to_string() != value {
            return Err(Error::Invalid("month must be YYYY-MM"));
        }
        Ok(month)
    }
}
impl fmt::Display for Month {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}", self.0.year(), self.0.month())
    }
}
impl From<Month> for String {
    fn from(month: Month) -> Self {
        month.to_string()
    }
}
impl Month {
    pub(crate) fn next(self) -> Result<Self, Error> {
        let next = self
            .0
            .checked_add_months(chrono::Months::new(1))
            .filter(|date| date.year() <= 9999)
            .ok_or(Error::Invalid("calendar limit"))?;
        Ok(Self(next))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Producer,
    Control,
    Payables,
    Reviewer,
    Reader,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Principal {
    pub id: String,
    pub book: String,
    pub roles: Vec<Role>,
}
impl Principal {
    pub(crate) fn require(&self, role: Role) -> Result<(), Error> {
        if self.roles.contains(&role) {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub vendor: String,
    pub reference: String,
    pub cents: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Accrue {
        month: Month,
        item: Item,
    },
    Manifest {
        month: Month,
        supersedes: Option<i64>,
        items: Vec<Item>,
    },
    Revise {
        month: Month,
        vendor: String,
        reference: String,
        prior_cents: i64,
        cents: i64,
    },
    Invoice {
        vendor: String,
        reference: String,
        invoice: String,
        cents: i64,
    },
    Approve {
        vendor: String,
        invoice: String,
    },
    Close {
        month: Month,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: String,
    pub command: Command,
}
pub(crate) fn identifier(s: &str) -> Result<(), Error> {
    if s.is_empty()
        || s.len() > 128
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
    {
        Err(Error::Invalid(
            "identifier must be 1..128 ASCII letters, digits or -_.:/",
        ))
    } else {
        Ok(())
    }
}
impl Item {
    fn validate(&self) -> Result<(), Error> {
        identifier(&self.vendor)?;
        identifier(&self.reference)?;
        if self.cents <= 0 {
            return Err(Error::Invalid("accrual must be positive USD cents"));
        }
        Ok(())
    }
}
impl Request {
    pub(crate) fn validate(&self, actor: &Principal) -> Result<(), Error> {
        identifier(&actor.id)?;
        identifier(&actor.book)?;
        identifier(&self.id)?;
        match &self.command {
            Command::Accrue { item, .. } => {
                actor.require(Role::Producer)?;
                item.validate()
            }
            Command::Manifest { items, .. } => {
                actor.require(Role::Control)?;
                if items.len() > 10_000 {
                    return Err(Error::Invalid("manifest exceeds 10,000 items"));
                }
                let mut keys = BTreeSet::new();
                for item in items {
                    item.validate()?;
                    if !keys.insert((&item.vendor, &item.reference)) {
                        return Err(Error::Invalid("duplicate manifest reference"));
                    }
                }
                Ok(())
            }
            Command::Invoice {
                vendor,
                reference,
                invoice,
                cents,
            } => {
                actor.require(Role::Payables)?;
                identifier(vendor)?;
                identifier(reference)?;
                identifier(invoice)?;
                if *cents < 0 {
                    return Err(Error::Invalid("invoice must be nonnegative USD cents"));
                }
                Ok(())
            }
            Command::Revise {
                vendor,
                reference,
                prior_cents,
                cents,
                ..
            } => {
                actor.require(Role::Producer)?;
                identifier(vendor)?;
                identifier(reference)?;
                if *prior_cents < 0 || *cents < 0 || cents == prior_cents {
                    return Err(Error::Invalid(
                        "revision must change a nonnegative estimate",
                    ));
                }
                Ok(())
            }
            Command::Approve { vendor, invoice } => {
                actor.require(Role::Reviewer)?;
                identifier(vendor)?;
                identifier(invoice)
            }
            Command::Close { .. } => actor.require(Role::Reviewer),
        }
    }
}
