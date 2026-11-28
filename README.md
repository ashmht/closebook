# Closebook

Closebook is a Rust and PostgreSQL subledger for closing vendor expenses. A controller needs to answer two questions. Did every expected service make it into the month's books? If a final invoice arrives next month, can we explain both the signed-off balance and the cost we know today?

A balanced journal alone cannot answer the first question. If receiving omits a $600 support receipt, both its debit and credit are missing and the journal still balances. Even matching totals can hide one service substituted for another.

## Architecture

1. **Capture the evidence.** Receiving submits an estimate identified by vendor and service reference. Purchasing separately supplies a manifest of expected references and amounts. At close, a full comparison identifies missing receipts, unexpected receipts and amount mismatches. A discrepancy blocks sign-off and tells the controller which record to investigate.
2. **Commit the accounting decision.** Each accepted command locks one book's head row. The command, its sequence, any transfers and the updated book head commit in one PostgreSQL transaction. Closing takes the same lock as posting. A receipt racing the close is either included in the check or reaches a closed month and is rejected. An identical retry by the same principal returns the original sequence.
3. **Preserve both views of the month.** Each transfer records its booked month and links to the receipt that identifies the service month. The close sequence identifies the exact history the controller signed off. When payables submits a final invoice, a different principal approves it and the engine books the difference in the open period. The same transfers explain both the booked expense and the latest cost of that month's services. [Command handling](src/lib.rs) · [Close comparison and reports](src/reporting.rs)

| Design choice | What it buys | What it costs |
| --- | --- | --- |
| Compare independent evidence by reference | Catches substitutions that a count or dollar-total check would miss. | Purchasing must supply a complete manifest. A service omitted by both sources remains invisible. |
| Serialize commands per book | Posting and closing agree on one exact cutoff. Other books can advance independently. | A busy book has one writer at a time. Splitting it would require a way to establish one close cutoff across the pieces. |
| Append corrections and retain both months | Finance can reproduce a previously issued report and trace a later variance to its approval. | A downstream report must distinguish booked expense from service cost and retain its cutoff sequence. Historical posting rules must remain available for replay. |

## Follow one invoice across the close

Requires stable Rust, Docker Compose and a local port 55432.

```sh
docker compose up -d --wait
export DATABASE_URL=postgres://closebook:localdemo@localhost:55432/closebook
cargo run -- demo
cargo test --all-targets
```

The demo creates an isolated book each run. A carrier estimated a delivery at $2,400. A software vendor supplied $600 of support. Purchasing expects both receipts. The first close identifies the missing support receipt by reference. After backfill, June closes at $3,000. The carrier then sends a $2,436 invoice. A payables agent proposes it, an independent reviewer approves it, and July carries the $36 difference.

| Question | Result |
| --- | --- |
| What expense was booked in June? | $3,000 at close and after approval |
| What do June services cost using the newest approved evidence? | $3,036, including the $600 support accrual |
| Which entry moved the number? | The July approval links to the carrier invoice, original receipt, rule version and both actors. |

A corrected manifest supersedes a specific prior manifest sequence. A producer can revise an erroneous estimate with a compensating transfer in the open month. Setting an estimate to zero cancels that receipt.

### Accounting scope

A book represents one accounting entity in USD, with one final invoice per service reference. The reference can identify a shipment, software contract or service milestone. An accrued service can stay open across periods until an invoice arrives. An invoice presented for approval must reference an active receipt. An unmatched invoice can be retried after its receipt arrives. Separate subledger workflows would be needed for partial invoices, credit notes, currencies and formal restatements. The example company books approved differences in the current open month. A deployment would need its controller's materiality and restatement policy.

## Run the HTTP service

```sh
cargo run -- install
cargo run -- init operations 2026-06
export CLOSEBOOK_KEYS='{"example-producer-key":{"book":"operations","id":"receiving","roles":["producer"]},"example-reader-key":{"book":"operations","id":"auditor","roles":["reader"]}}'
cargo run -- serve
```

```sh
curl -s http://127.0.0.1:8080/v1/events \
  -H 'Authorization: Bearer example-producer-key' -H 'Content-Type: application/json' \
  -d '{"id":"rcv-42","command":{"type":"accrue","month":"2026-06","item":{"vendor":"carrier","reference":"delivery-42","cents":240000}}}'
curl -s 'http://127.0.0.1:8080/v1/months/2026-06?through=1' -H 'Authorization: Bearer example-reader-key'
```

| Interface | Contract |
| --- | --- |
| POST /v1/events | Typed commands: accrue, revise, manifest, invoice, approve, close. Returns the committed sequence and replay status. |
| GET /v1/events/{seq} | Original accepted command, principal, rule version and recording timestamp. |
| GET /v1/events?after=0&limit=100 | Ordered change feed with posted transfers. Consumers checkpoint their last committed sequence. |
| GET /v1/months/{YYYY-MM}?through=N | Booked expense, service-period expense and evidence through a committed sequence. Alternatively pass an inclusive RFC 3339 recorded_by timestamp. Omit the cutoff for the latest view. |

Each server-configured bearer key binds a principal to a book and roles. A request body cannot assert an identity, role or book. Give the control-file adapter the control role, payables the payables role and a controller the reviewer role. The engine checks the principal IDs even if a single actor holds both roles. Agents use the same HTTP contract. Demo keys are for loopback use. A deployed service would use an authenticated gateway or workload identity, transport security, key rotation and separate migration credentials.

## Correctness and operating boundaries

- **Acceptance and posting.** Every successful command locks its book head and appends an input and its effects in one PostgreSQL transaction. The receipt returned after commit is the client acknowledgment. The stable request identity is (book, actor, request ID). Redelivery with identical decoded content returns the original sequence, even after close. Changed content returns conflict. Separate business keys protect against duplicate receipts and invoices under fresh IDs.
- **Knowledge time.** Each book has a gap-free sequence of accepted commands. The close sequence freezes the precise committed prefix visible at sign-off. The database assigns a nondecreasing recording timestamp while the writer holds the book lock. A calendar-time query resolves to the last recorded sequence at or before its cutoff. Recording time describes acceptance inside the transaction. It can precede external commit visibility. Use the returned sequence to reproduce an exact report. Rejected requests roll back and consume no sequence. Operational logging of rejected attempts is a separate production control.
- **Period serialization.** Closing and posting acquire the same book lock. A racing receipt either commits first and participates in the comparison, or observes the newly opened period. Other books have independent locks. One busy book has a single writer at a time. The contention experiment below measures the tradeoff on a given machine.
- **Accounting.** All input amounts are integer USD cents. Each transfer contains one debit and one credit for the same positive amount. Reports sum in 128 bits. An accrual debits expense and credits accrued liabilities. Approval clears the accrued balance, recognizes the invoice payable and posts the residual to expense. The lower-invoice and zero-invoice paths credit expense.
- **Audit and replay.** History tables reject update, delete and truncate through ordinary SQL. The database owner remains trusted. The reader can export accepted commands and balanced transfers. Replaying accepted v1 inputs under the same rules reconstructs postings in a new book. Future revisions must retain dispatch for historical rule versions. A consumer exporting to an ERP must use a stable sink-side key such as (book, sequence, line) and reconcile acknowledgments.
- **Completeness.** The manifest must come from an independently controlled source with full period coverage. A missing file blocks close, an explicit empty file permits a truly empty period, and a receipt producer cannot attest to their own period. The ledger cannot discover a transaction absent from both sources. A known invoice awaiting approval also blocks close.

The PostgreSQL tests exercise concurrent deliveries, restart and replay, simultaneous approvals, close/post races, corrections, direct mutation attempts, book isolation, self-approval, equal-total substitutions and both signs of invoice variance. The HTTP test also leaves a committed response unread, kills the service, restarts it, and retries the request. The original sequence and one financial effect survive. [Ledger tests](tests/ledger.rs) · [HTTP recovery test](tests/api.py)

## Measure contention

With the same DATABASE_URL, run `cargo build --locked && python3 tests/load.py`. The driver sends 960 HTTP commands from 16 clients, including 192 duplicates. It runs once against one book and again against eight independent books, checks every ending balance and counts accepted postings. It prints requests per second and latency percentiles. Results include HTTP, database round trips and the Python client on the same host. Compare the two runs on the same machine.
