use closebook::{Ack, Command, Error, Ledger, Month, Principal, Request, Role};
use serde_json::{Value, json};
use sqlx::PgPool;

struct TestBook {
    ledger: Ledger,
    pool: PgPool,
    name: String,
}

impl TestBook {
    async fn new() -> Self {
        let pool = PgPool::connect(
            &std::env::var("DATABASE_URL")
                .expect("set DATABASE_URL to a disposable PostgreSQL database"),
        )
        .await
        .unwrap();
        let ledger = Ledger::new(pool.clone());
        static INSTALLED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
        INSTALLED
            .get_or_init(|| async { ledger.install().await.unwrap() })
            .await;
        let name: String = sqlx::query_scalar("SELECT gen_random_uuid()::text")
            .fetch_one(&pool)
            .await
            .unwrap();
        ledger.create_book(&name, june()).await.unwrap();
        Self { ledger, pool, name }
    }
    fn actor(&self, id: &str) -> Principal {
        let roles = match id {
            "ops" => vec![Role::Producer],
            "control" => vec![Role::Control],
            "ap" => vec![Role::Payables, Role::Reviewer],
            "finance" => vec![Role::Reviewer, Role::Reader],
            _ => vec![Role::Reader],
        };
        Principal {
            id: id.into(),
            book: self.name.clone(),
            roles,
        }
    }
    async fn submit(&self, id: &str, key: &str, command: Value) -> Result<Ack, Error> {
        self.ledger
            .execute(
                &self.actor(id),
                &Request {
                    id: key.into(),
                    command: serde_json::from_value(command).unwrap(),
                },
            )
            .await
    }
}
fn june() -> Month {
    "2026-06".to_owned().try_into().unwrap()
}
fn item(reference: &str, cents: i64) -> Value {
    json!({"vendor":"carrier","reference":reference,"cents":cents})
}
fn accrue(reference: &str, cents: i64) -> Value {
    json!({"type":"accrue","month":"2026-06","item":item(reference,cents)})
}
fn manifest(items: Vec<Value>) -> Value {
    json!({"type":"manifest","month":"2026-06","items":items})
}
fn close() -> Value {
    json!({"type":"close","month":"2026-06"})
}
fn invoice(cents: i64) -> Value {
    json!({"type":"invoice","vendor":"carrier","reference":"delivery","invoice":"INV-17","cents":cents})
}
fn approve() -> Value {
    json!({"type":"approve","vendor":"carrier","invoice":"INV-17"})
}

#[tokio::test]
async fn equal_totals_do_not_hide_substituted_receipts() {
    let b = TestBook::new().await;
    b.submit("ops", "one", accrue("unexpected", 500))
        .await
        .unwrap();
    let original = b
        .submit("control", "manifest", manifest(vec![item("missing", 500)]))
        .await
        .unwrap();
    let Err(Error::Gaps(gaps)) = b.submit("finance", "close", close()).await else {
        panic!("expected discrepancies");
    };
    assert_eq!(gaps.len(), 2);
    assert_eq!(
        (&*gaps[0].reference, gaps[0].received_cents),
        ("missing", None)
    );
    assert_eq!(
        (&*gaps[1].reference, gaps[1].expected_cents),
        ("unexpected", None)
    );
    let mut stale = manifest(vec![item("unexpected", 500)]);
    assert!(matches!(
        b.submit("control", "replacement", stale.clone()).await,
        Err(Error::Conflict(_))
    ));
    stale["supersedes"] = json!(original.sequence);
    b.submit("control", "replacement", stale).await.unwrap();
    b.submit("finance", "close", close()).await.unwrap();
}

#[tokio::test]
async fn duplicate_delivery_across_connections_and_restart_posts_once() {
    let b = TestBook::new().await;
    let (a, z) = tokio::join!(
        b.submit("ops", "retry", accrue("delivery", 700)),
        b.submit("ops", "retry", accrue("delivery", 700))
    );
    let (a, z) = (a.unwrap(), z.unwrap());
    assert_ne!(a.replayed, z.replayed);
    assert_eq!(a.sequence, z.sequence);
    let fresh_pool = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    let restarted = Ledger::new(fresh_pool);
    let request = Request {
        id: "retry".into(),
        command: serde_json::from_value(accrue("delivery", 700)).unwrap(),
    };
    let retry = restarted.execute(&b.actor("ops"), &request).await.unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.sequence, a.sequence);
    assert!(matches!(
        b.submit("ops", "retry", accrue("delivery", 701)).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        b.submit("ops", "new-key", accrue("delivery", 700)).await,
        Err(Error::Conflict(_))
    ));
    let r = restarted
        .report(&b.actor("finance"), june(), None)
        .await
        .unwrap();
    assert_eq!(
        (r.through, r.booked_expense_cents, r.evidence.len()),
        (1, 700, 1)
    );
}

#[tokio::test]
async fn late_invoices_keep_close_stable_and_replay_from_accepted_inputs() {
    for actual in [0, 900, 1_000, 1_125] {
        let b = TestBook::new().await;
        b.submit("ops", "receipt", accrue("delivery", 1_000))
            .await
            .unwrap();
        b.submit(
            "control",
            "manifest",
            manifest(vec![item("delivery", 1_000)]),
        )
        .await
        .unwrap();
        let cut = b
            .submit("finance", "close", close())
            .await
            .unwrap()
            .sequence;
        assert!(matches!(
            b.submit("ops", "backdate", accrue("late", 99)).await,
            Err(Error::Period)
        ));
        b.submit("ap", "invoice", invoice(actual)).await.unwrap();
        assert!(matches!(
            b.submit("ap", "self", approve()).await,
            Err(Error::SelfApproval)
        ));
        let (first, second) = tokio::join!(
            b.submit("finance", "yes", approve()),
            b.submit("finance", "also-yes", approve())
        );
        assert!(matches!(
            (first, second),
            (Ok(_), Err(Error::Conflict(_))) | (Err(Error::Conflict(_)), Ok(_))
        ));
        let reader = b.actor("finance");
        let sealed = b.ledger.report(&reader, june(), Some(cut)).await.unwrap();
        let now = b.ledger.report(&reader, june(), None).await.unwrap();
        assert_eq!(
            (sealed.booked_expense_cents, sealed.service_expense_cents),
            (1000, 1000)
        );
        assert_eq!(
            (now.booked_expense_cents, now.service_expense_cents),
            (1000, i128::from(actual))
        );
        assert_eq!(now.closed_at_sequence, Some(cut));
        let july = b
            .ledger
            .report(&reader, "2026-07".to_owned().try_into().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(july.booked_expense_cents, i128::from(actual) - 1000);
        let replay = TestBook::new().await;
        let events = b.ledger.changes(&reader, 0, 100).await.unwrap();
        for e in events {
            let ack = replay
                .submit(
                    e["actor"].as_str().unwrap(),
                    e["request_id"].as_str().unwrap(),
                    e["body"].clone(),
                )
                .await
                .unwrap();
            assert_eq!(Some(ack.sequence), e["seq"].as_i64());
        }
        let rebuilt = replay
            .ledger
            .report(&replay.actor("finance"), june(), None)
            .await
            .unwrap();
        let entries = |r: &closebook::Report| {
            r.evidence
                .iter()
                .map(|e| (e.sequence, e.debit.clone(), e.credit.clone(), e.cents))
                .collect::<Vec<_>>()
        };
        assert_eq!(entries(&now), entries(&rebuilt));
    }
}

#[tokio::test]
async fn period_close_racing_a_post_observes_one_serial_order() {
    let b = TestBook::new().await;
    b.submit("control", "empty", manifest(vec![]))
        .await
        .unwrap();
    let (locked, posted) = tokio::join!(
        b.submit("finance", "close", close()),
        b.submit("ops", "race", accrue("delivery", 100))
    );
    assert!(matches!(
        (locked, posted),
        (Ok(_), Err(Error::Period)) | (Err(Error::Gaps(_)), Ok(_))
    ));
}

#[tokio::test]
async fn revisions_are_append_only_and_require_current_amount() {
    let b = TestBook::new().await;
    b.submit("ops", "receipt", accrue("delivery", i64::MAX))
        .await
        .unwrap();
    let revise = |old, new| json!({"type":"revise","month":"2026-06","vendor":"carrier","reference":"delivery","prior_cents":old,"cents":new});
    b.submit("ops", "revision", revise(i64::MAX, 900_i64))
        .await
        .unwrap();
    assert!(matches!(
        b.submit("ops", "stale", revise(i64::MAX, 0)).await,
        Err(Error::Conflict(_))
    ));
    let initial = b
        .ledger
        .report(&b.actor("finance"), june(), Some(1))
        .await
        .unwrap();
    assert_eq!(initial.service_expense_cents, i128::from(i64::MAX));
    b.submit("control", "manifest", manifest(vec![item("delivery", 900)]))
        .await
        .unwrap();
    b.submit("ap", "invoice", invoice(950)).await.unwrap();
    assert!(matches!(
        b.submit("finance", "close", close()).await,
        Err(Error::Conflict(_))
    ));
    b.submit("finance", "approve", approve()).await.unwrap();
    b.submit("finance", "close", close()).await.unwrap();
    let err = sqlx::query("UPDATE transfers SET cents=1 WHERE book=$1")
        .bind(&b.name)
        .execute(&b.pool)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("append-only"));
}

#[tokio::test]
async fn missing_manifest_permissions_and_book_isolation() {
    let b = TestBook::new().await;
    assert!(matches!(
        b.submit("finance", "close", close()).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        b.submit("finance", "fake", accrue("delivery", 100)).await,
        Err(Error::Forbidden)
    ));
    let mut mixed = b.actor("ops");
    mixed.roles.push(Role::Control);
    b.submit("ops", "one", accrue("delivery", 100))
        .await
        .unwrap();
    let request = Request {
        id: "own-file".into(),
        command: serde_json::from_value(manifest(vec![item("delivery", 100)])).unwrap(),
    };
    b.ledger.execute(&mixed, &request).await.unwrap();
    assert!(matches!(
        b.submit("finance", "close", close()).await,
        Err(Error::Conflict(_))
    ));
    let other = TestBook::new().await;
    assert!(matches!(
        other.ledger.event(&other.actor("finance"), 1).await,
        Err(Error::Missing(_))
    ));
    assert!(
        other
            .ledger
            .changes(&other.actor("finance"), 0, 50)
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
fn wire_contract_rejects_invalid_months_and_unknown_fields() {
    for month in ["2026-00", "2026-13", "26-1", "0000-06"] {
        assert!(Month::try_from(month.to_owned()).is_err());
    }
    let extra = json!({"type":"close","month":"2026-06","actor":"controller"});
    assert!(serde_json::from_value::<Command>(extra).is_err());
}
