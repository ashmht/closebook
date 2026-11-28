use closebook::{Command, Error, Item, Ledger, Month, Principal, Request, Role};
use sqlx::PgPool;

pub async fn run(ledger: Ledger, pool: &PgPool) -> Result<(), Error> {
    ledger.install().await?;
    let book: String = sqlx::query_scalar("SELECT 'demo-' || gen_random_uuid()::text")
        .fetch_one(pool)
        .await?;
    let actor = |id: &str, roles| Principal {
        id: id.into(),
        book: book.clone(),
        roles,
    };
    let ops = actor("receiving", vec![Role::Producer]);
    let control = actor("purchasing", vec![Role::Control]);
    let ap = actor("payables-agent", vec![Role::Payables, Role::Reviewer]);
    let reviewer = actor("controller", vec![Role::Reviewer, Role::Reader]);
    let month = Month::try_from("2026-06".to_owned())?;
    ledger.create_book(&book, month).await?;
    let freight = Item {
        vendor: "northline".into(),
        reference: "freight-491".into(),
        cents: 240_000,
    };
    let software = Item {
        vendor: "daymark".into(),
        reference: "support-jun".into(),
        cents: 60_000,
    };
    let req = |id: &str, command| Request {
        id: id.into(),
        command,
    };
    let receipt = req(
        "receipt-1",
        Command::Accrue {
            month,
            item: freight.clone(),
        },
    );
    let first = ledger.execute(&ops, &receipt).await?;
    let retry = ledger.execute(&ops, &receipt).await?;
    println!(
        "Freight receipt recorded at #{}. Duplicate returned #{}.",
        first.sequence, retry.sequence
    );
    ledger
        .execute(
            &control,
            &req(
                "closing-file",
                Command::Manifest {
                    month,
                    supersedes: None,
                    items: vec![freight.clone(), software.clone()],
                },
            ),
        )
        .await?;
    let close = req("close-june", Command::Close { month });
    match ledger.execute(&reviewer, &close).await {
        Err(Error::Gaps(gaps)) => println!(
            "Close blocked. Missing evidence: {}",
            serde_json::to_string(&gaps)?
        ),
        Err(error) => return Err(error),
        Ok(_) => return Err(Error::Conflict("demo expected a missing receipt")),
    }
    ledger
        .execute(
            &ops,
            &req(
                "backfill-2",
                Command::Accrue {
                    month,
                    item: software,
                },
            ),
        )
        .await?;
    let locked = ledger.execute(&reviewer, &close).await?.sequence;
    ledger
        .execute(
            &ap,
            &req(
                "inv-1",
                Command::Invoice {
                    vendor: freight.vendor.clone(),
                    reference: freight.reference,
                    invoice: "F-381".into(),
                    cents: 243_600,
                },
            ),
        )
        .await?;
    let approve = req(
        "review-1",
        Command::Approve {
            vendor: freight.vendor,
            invoice: "F-381".into(),
        },
    );
    match ledger.execute(&ap, &approve).await {
        Err(Error::SelfApproval) => println!("Self-approval rejected."),
        Err(error) => return Err(error),
        Ok(_) => return Err(Error::Conflict("demo expected independent approval")),
    }
    ledger.execute(&reviewer, &approve).await?;
    let at_close = ledger.report(&reviewer, month, Some(locked)).await?;
    let now = ledger.report(&reviewer, month, None).await?;
    println!(
        "June as closed (#{}): {} cents. June services as now known (#{}): {} cents.",
        locked, at_close.booked_expense_cents, now.through, now.service_expense_cents
    );
    println!("{}", serde_json::to_string_pretty(&now)?);
    Ok(())
}
