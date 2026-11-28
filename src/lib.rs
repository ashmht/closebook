//! A transactional subledger for vendor accruals and invoice true-ups.
mod model;
mod posting;
mod reporting;
pub use model::{Command, Item, Month, Principal, Request, Role};
use posting::Posting;
pub use reporting::{Evidence, Gap, Report};
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};

type Tx<'a> = Transaction<'a, Postgres>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("principal lacks permission")]
    Forbidden,
    #[error("maker cannot approve their own invoice")]
    SelfApproval,
    #[error("{0}")]
    Conflict(&'static str),
    #[error("{0}")]
    Missing(&'static str),
    #[error("period is not open for this operation")]
    Period,
    #[error("independent manifest differs from receipts")]
    Gaps(Vec<Gap>),
    #[error("database operation failed")]
    Database(#[from] sqlx::Error),
    #[error("command encoding failed")]
    Encoding(#[from] serde_json::Error),
}

#[derive(Clone)]
pub struct Ledger {
    pool: PgPool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Ack {
    pub sequence: i64,
    pub replayed: bool,
}

impl Ledger {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Run at deployment before starting writers. Serializes overlapping initializations.
    pub async fn install(&self) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(72413017)")
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn create_book(&self, book: &str, first: Month) -> Result<(), Error> {
        model::identifier(book)?;
        sqlx::query("INSERT INTO books(book,open_month) VALUES ($1,$2)")
            .bind(book)
            .bind(first.to_string())
            .execute(&self.pool)
            .await
            .map_err(classify_write)?;
        Ok(())
    }

    pub async fn execute(&self, actor: &Principal, request: &Request) -> Result<Ack, Error> {
        request.validate(actor)?;
        let book = &actor.book;
        let body = serde_json::to_value(&request.command)?;
        let mut tx = self.pool.begin().await?;
        let (head, open): (i64, String) =
            sqlx::query_as("SELECT head,open_month FROM books WHERE book=$1 FOR UPDATE")
                .bind(book)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::Missing("unknown book"))?;
        let original: Option<(i64, serde_json::Value)> = sqlx::query_as(
            "SELECT seq,body FROM events WHERE book=$1 AND actor=$2 AND request_id=$3",
        )
        .bind(book)
        .bind(&actor.id)
        .bind(&request.id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((sequence, original_body)) = original {
            if original_body != body {
                return Err(Error::Conflict("request ID already has different content"));
            }
            tx.commit().await?;
            return Ok(Ack {
                sequence,
                replayed: true,
            });
        }

        let seq = head
            .checked_add(1)
            .ok_or(Error::Conflict("sequence exhausted"))?;
        sqlx::query(
            "INSERT INTO events(book,seq,actor,request_id,body,rule_version,recorded_at)
                     VALUES ($1,$2,$3,$4,$5,1,GREATEST(clock_timestamp(),
                         (SELECT recorded_at FROM events WHERE book=$1 AND seq=($2::bigint - 1))))",
        )
        .bind(book)
        .bind(seq)
        .bind(&actor.id)
        .bind(&request.id)
        .bind(body)
        .execute(&mut *tx)
        .await?;
        let open_month = Month::try_from(open)?;
        let next_month = apply_command(&mut tx, actor, seq, open_month, &request.command).await?;
        sqlx::query("UPDATE books SET head=$2,open_month=$3 WHERE book=$1")
            .bind(book)
            .bind(seq)
            .bind(next_month.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Ack {
            sequence: seq,
            replayed: false,
        })
    }
}

async fn apply_command(
    tx: &mut Tx<'_>,
    actor: &Principal,
    seq: i64,
    open_month: Month,
    command: &Command,
) -> Result<Month, Error> {
    let book = &actor.book;
    match command {
        Command::Accrue { month, item } => {
            require_open(*month, open_month)?;
            sqlx::query(
                "INSERT INTO receipts(book,vendor,reference,service_month,cents,seq)
                 VALUES ($1,$2,$3,$4,$5,$6)",
            )
            .bind(book)
            .bind(&item.vendor)
            .bind(&item.reference)
            .bind(month.to_string())
            .bind(item.cents)
            .bind(seq)
            .execute(&mut **tx)
            .await
            .map_err(classify_write)?;
            let mut journal = Journal::new(book, seq, *month, &item.vendor, &item.reference);
            journal.transfer(tx, Posting::accrual(item.cents)).await?;
        }
        Command::Revise {
            month,
            vendor,
            reference,
            prior_cents,
            cents,
        } => {
            require_open(*month, open_month)?;
            let current: Option<(i64, bool)> = sqlx::query_as(
                "SELECT r.cents, EXISTS(
                    SELECT 1 FROM invoices i
                    WHERE (i.book,i.vendor,i.reference) = (r.book,r.vendor,r.reference)
                 )
                 FROM current_receipts r
                 WHERE book=$1 AND vendor=$2 AND reference=$3 AND service_month=$4",
            )
            .bind(book)
            .bind(vendor)
            .bind(reference)
            .bind(month.to_string())
            .fetch_optional(&mut **tx)
            .await?;
            let (previous, invoiced) =
                current.ok_or(Error::Missing("unknown receipt in period"))?;
            if invoiced || previous != *prior_cents {
                return Err(Error::Conflict("receipt invoiced or estimate changed"));
            }
            sqlx::query(
                "INSERT INTO revisions(book,vendor,reference,seq,cents) VALUES ($1,$2,$3,$4,$5)",
            )
            .bind(book)
            .bind(vendor)
            .bind(reference)
            .bind(seq)
            .bind(cents)
            .execute(&mut **tx)
            .await?;
            let mut journal = Journal::new(book, seq, *month, vendor, reference);
            if let Some(posting) = Posting::revise_estimate(previous, *cents) {
                journal.transfer(tx, posting).await?;
            }
        }
        Command::Manifest {
            month,
            supersedes,
            items,
        } => {
            require_open(*month, open_month)?;
            write_manifest(tx, book, *month, seq, *supersedes, items).await?;
        }
        Command::Invoice {
            vendor,
            reference,
            invoice,
            cents,
        } => {
            let estimate: Option<i64> = sqlx::query_scalar(
                "SELECT cents FROM current_receipts WHERE book=$1 AND vendor=$2 AND reference=$3",
            )
            .bind(book)
            .bind(vendor)
            .bind(reference)
            .fetch_optional(&mut **tx)
            .await?;
            if estimate.unwrap_or(0) == 0 {
                return Err(Error::Missing("active receipt required"));
            }
            sqlx::query(
                "INSERT INTO invoices(book,vendor,reference,invoice,cents,seq)
                 VALUES ($1,$2,$3,$4,$5,$6)",
            )
            .bind(book)
            .bind(vendor)
            .bind(reference)
            .bind(invoice)
            .bind(cents)
            .bind(seq)
            .execute(&mut **tx)
            .await
            .map_err(classify_write)?;
        }
        Command::Approve { vendor, invoice } => {
            approve(tx, actor, seq, open_month, vendor, invoice).await?;
        }
        Command::Close { month } => {
            require_open(*month, open_month)?;
            reporting::verify_close(tx, book, *month).await?;
            return month.next();
        }
    }
    Ok(open_month)
}

fn classify_write(error: sqlx::Error) -> Error {
    if let Some(db) = error.as_database_error() {
        if db.is_unique_violation() {
            return Error::Conflict("business reference already exists");
        }
        if db.is_foreign_key_violation() {
            return Error::Missing("referenced record is missing");
        }
    }
    Error::Database(error)
}

fn require_open(requested: Month, open: Month) -> Result<(), Error> {
    if requested == open {
        Ok(())
    } else {
        Err(Error::Period)
    }
}

async fn write_manifest(
    tx: &mut Tx<'_>,
    book: &str,
    month: Month,
    seq: i64,
    supersedes: Option<i64>,
    items: &[Item],
) -> Result<(), Error> {
    let month = month.to_string();
    let latest: Option<i64> =
        sqlx::query_scalar("SELECT max(seq) FROM manifests WHERE book=$1 AND month=$2")
            .bind(book)
            .bind(&month)
            .fetch_one(&mut **tx)
            .await?;
    if latest != supersedes {
        return Err(Error::Conflict("manifest revision mismatch"));
    }
    sqlx::query("INSERT INTO manifests(book,month,seq) VALUES ($1,$2,$3)")
        .bind(book)
        .bind(&month)
        .bind(seq)
        .execute(&mut **tx)
        .await?;
    let vendors: Vec<_> = items.iter().map(|i| i.vendor.as_str()).collect();
    let references: Vec<_> = items.iter().map(|i| i.reference.as_str()).collect();
    let amounts: Vec<_> = items.iter().map(|i| i.cents).collect();
    sqlx::query(
        "INSERT INTO expected(book,month,manifest_seq,vendor,reference,cents)
         SELECT $1,$2,$3,* FROM unnest($4::text[],$5::text[],$6::bigint[])",
    )
    .bind(book)
    .bind(month)
    .bind(seq)
    .bind(vendors)
    .bind(references)
    .bind(amounts)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

struct Journal<'a> {
    book: &'a str,
    seq: i64,
    month: Month,
    vendor: &'a str,
    reference: &'a str,
    line: i16,
}
impl<'a> Journal<'a> {
    fn new(book: &'a str, seq: i64, month: Month, vendor: &'a str, reference: &'a str) -> Self {
        Self {
            book,
            seq,
            month,
            vendor,
            reference,
            line: 0,
        }
    }
    async fn transfer(&mut self, tx: &mut Tx<'_>, posting: Posting) -> Result<(), Error> {
        self.line += 1;
        sqlx::query(
            "INSERT INTO transfers(book,seq,line,booked_month,vendor,reference,debit,credit,cents)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        )
        .bind(self.book)
        .bind(self.seq)
        .bind(self.line)
        .bind(self.month.to_string())
        .bind(self.vendor)
        .bind(self.reference)
        .bind(posting.debit.as_str())
        .bind(posting.credit.as_str())
        .bind(posting.cents)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

async fn approve(
    tx: &mut Tx<'_>,
    actor: &Principal,
    seq: i64,
    month: Month,
    vendor: &str,
    invoice: &str,
) -> Result<(), Error> {
    let (reference, estimate, actual, maker): (String, i64, i64, String) = sqlx::query_as(
        "SELECT i.reference, r.cents, i.cents, e.actor
         FROM invoices i
         JOIN current_receipts r USING (book,vendor,reference)
         JOIN events e ON (e.book,e.seq) = (i.book,i.seq)
         WHERE i.book=$1 AND i.vendor=$2 AND i.invoice=$3",
    )
    .bind(&actor.book)
    .bind(vendor)
    .bind(invoice)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Missing("unknown invoice"))?;
    if maker == actor.id {
        return Err(Error::SelfApproval);
    }
    sqlx::query("INSERT INTO approvals(book,vendor,invoice,seq) VALUES ($1,$2,$3,$4)")
        .bind(&actor.book)
        .bind(vendor)
        .bind(invoice)
        .bind(seq)
        .execute(&mut **tx)
        .await
        .map_err(classify_write)?;
    let mut journal = Journal::new(&actor.book, seq, month, vendor, &reference);
    for posting in Posting::approve_invoice(estimate, actual) {
        journal.transfer(tx, posting).await?;
    }
    Ok(())
}
