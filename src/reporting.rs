use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;

use crate::{Error, Ledger, Month, Principal, Role, Tx};

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Gap {
    pub vendor: String,
    pub reference: String,
    pub expected_cents: Option<i64>,
    pub received_cents: Option<i64>,
}
pub(crate) async fn verify_close(tx: &mut Tx<'_>, book: &str, month: Month) -> Result<(), Error> {
    let month = month.to_string();
    let manifest: Option<i64> =
        sqlx::query_scalar("SELECT max(seq) FROM manifests WHERE book=$1 AND month=$2")
            .bind(book)
            .bind(&month)
            .fetch_one(&mut **tx)
            .await?;
    let seq = manifest.ok_or(Error::Conflict("independent manifest missing"))?;
    let overlap: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM events p JOIN events m ON m.book=p.book AND m.seq=$2 AND m.actor=p.actor
         WHERE p.book=$1 AND p.body->>'type' IN ('accrue','revise') AND p.body->>'month'=$3)")
        .bind(book).bind(seq).bind(&month).fetch_one(&mut **tx).await?;
    if overlap {
        return Err(Error::Conflict(
            "manifest signer also produced receipts in this month",
        ));
    }
    let rows = sqlx::query(
        "WITH control AS (SELECT * FROM expected WHERE book=$1 AND month=$2 AND manifest_seq=$3),
              actual AS (SELECT * FROM current_receipts WHERE book=$1 AND service_month=$2 AND cents>0)
         SELECT vendor,reference,c.cents AS expected,r.cents AS received
         FROM control c FULL JOIN actual r USING (vendor,reference)
         WHERE c.cents IS DISTINCT FROM r.cents ORDER BY vendor,reference")
        .bind(book).bind(&month).bind(seq).fetch_all(&mut **tx).await?;
    let gaps = rows
        .into_iter()
        .map(|r| {
            Ok(Gap {
                vendor: r.try_get("vendor")?,
                reference: r.try_get("reference")?,
                expected_cents: r.try_get("expected")?,
                received_cents: r.try_get("received")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    if !gaps.is_empty() {
        return Err(Error::Gaps(gaps));
    }
    let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM invoices i LEFT JOIN approvals a USING(book,vendor,invoice) WHERE i.book=$1 AND a.seq IS NULL)")
        .bind(book).fetch_one(&mut **tx).await?;
    if pending {
        return Err(Error::Conflict("invoices await independent approval"));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub sequence: i64,
    pub rule_version: i32,
    pub actor: String,
    pub request_id: String,
    pub recorded_at: DateTime<Utc>,
    pub service_month: String,
    pub booked_month: String,
    pub vendor: String,
    pub reference: String,
    pub receipt_sequence: i64,
    pub invoice: Option<String>,
    pub invoice_sequence: Option<i64>,
    pub invoice_maker: Option<String>,
    pub debit: String,
    pub credit: String,
    pub cents: i64,
}
#[derive(Debug, Serialize)]
pub struct Report {
    pub month: Month,
    pub through: i64,
    pub closed_at_sequence: Option<i64>,
    pub booked_expense_cents: i128,
    pub service_expense_cents: i128,
    pub evidence: Vec<Evidence>,
}
impl Ledger {
    /// Each row query is bounded by the same committed prefix. History tables cannot change.
    pub async fn report(
        &self,
        actor: &Principal,
        month: Month,
        through: Option<i64>,
    ) -> Result<Report, Error> {
        actor.require(Role::Reader)?;
        let book = &actor.book;
        let head: i64 = sqlx::query_scalar("SELECT head FROM books WHERE book=$1")
            .bind(book)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::Missing("unknown book"))?;
        let through = through.unwrap_or(head);
        if !(0..=head).contains(&through) {
            return Err(Error::Invalid(
                "through must be a committed sequence in this book",
            ));
        }
        let period = month.to_string();
        let closed_at_sequence = sqlx::query_scalar("SELECT seq FROM events WHERE book=$1 AND seq<=$2 AND body->>'type'='close' AND body->>'month'=$3")
            .bind(book).bind(through).bind(&period).fetch_optional(&self.pool).await?;
        let rows = sqlx::query(
            "SELECT t.*,e.actor,e.request_id,e.recorded_at,e.rule_version,r.service_month,r.seq AS receipt_seq,
                    a.invoice,i.seq AS invoice_seq,m.actor AS maker
             FROM transfers t JOIN events e USING(book,seq) JOIN receipts r USING(book,vendor,reference)
             LEFT JOIN approvals a ON (a.book,a.seq)=(t.book,t.seq)
             LEFT JOIN invoices i ON (i.book,i.vendor,i.invoice)=(a.book,a.vendor,a.invoice)
             LEFT JOIN events m ON (m.book,m.seq)=(i.book,i.seq)
             WHERE t.book=$1 AND t.seq<=$2 AND (t.booked_month=$3 OR r.service_month=$3) ORDER BY t.seq,t.line")
            .bind(book).bind(through).bind(&period).fetch_all(&self.pool).await?;
        let mut report = Report {
            month,
            through,
            closed_at_sequence,
            booked_expense_cents: 0,
            service_expense_cents: 0,
            evidence: Vec::new(),
        };
        for r in rows {
            let line = Evidence {
                sequence: r.try_get("seq")?,
                rule_version: r.try_get("rule_version")?,
                actor: r.try_get("actor")?,
                request_id: r.try_get("request_id")?,
                recorded_at: r.try_get("recorded_at")?,
                service_month: r.try_get("service_month")?,
                booked_month: r.try_get("booked_month")?,
                vendor: r.try_get("vendor")?,
                reference: r.try_get("reference")?,
                receipt_sequence: r.try_get("receipt_seq")?,
                invoice: r.try_get("invoice")?,
                invoice_sequence: r.try_get("invoice_seq")?,
                invoice_maker: r.try_get("maker")?,
                debit: r.try_get("debit")?,
                credit: r.try_get("credit")?,
                cents: r.try_get("cents")?,
            };
            let expense = if line.debit == "expense" {
                i128::from(line.cents)
            } else if line.credit == "expense" {
                -i128::from(line.cents)
            } else {
                0
            };
            if line.booked_month == period {
                report.booked_expense_cents += expense;
            }
            if line.service_month == period {
                report.service_expense_cents += expense;
            }
            report.evidence.push(line);
        }
        Ok(report)
    }

    pub async fn event(&self, actor: &Principal, seq: i64) -> Result<serde_json::Value, Error> {
        actor.require(Role::Reader)?;
        sqlx::query_scalar("SELECT to_jsonb(e) FROM events e WHERE book=$1 AND seq=$2")
            .bind(&actor.book)
            .bind(seq)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::Missing("unknown event"))
    }
}

impl Ledger {
    /// Resolve an inclusive database recording-time cutoff to a stable book prefix.
    pub async fn sequence_recorded_by(
        &self,
        actor: &Principal,
        time: DateTime<Utc>,
    ) -> Result<i64, Error> {
        actor.require(Role::Reader)?;
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(max(seq),0) FROM events WHERE book=$1 AND recorded_at<=$2",
        )
        .bind(&actor.book)
        .bind(time)
        .fetch_one(&self.pool)
        .await?)
    }

    /// A pull consumer checkpoints (book, seq) after its own sink commits.
    pub async fn changes(
        &self,
        actor: &Principal,
        after: i64,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>, Error> {
        actor.require(Role::Reader)?;
        if after < 0 || !(1..=500).contains(&limit) {
            return Err(Error::Invalid("invalid change-feed cursor or page size"));
        }
        let rows = sqlx::query_scalar(
            "SELECT to_jsonb(e) || jsonb_build_object('transfers',
                 COALESCE((SELECT jsonb_agg(to_jsonb(t) ORDER BY line) FROM transfers t WHERE (t.book,t.seq)=(e.book,e.seq)),'[]'::jsonb))
             FROM events e WHERE e.book=$1 AND e.seq>$2 ORDER BY e.seq LIMIT $3")
            .bind(&actor.book).bind(after).bind(limit).fetch_all(&self.pool).await?;
        Ok(rows)
    }
}
