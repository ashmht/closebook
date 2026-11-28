-- Writers lock one book head for the full command. All other relations are append-only.
CREATE TABLE IF NOT EXISTS books (
    book text PRIMARY KEY,
    open_month text NOT NULL,
    head bigint NOT NULL DEFAULT 0 CHECK (head >= 0)
);
CREATE TABLE IF NOT EXISTS events (
    book text NOT NULL REFERENCES books, seq bigint NOT NULL,
    actor text NOT NULL, request_id text NOT NULL, body jsonb NOT NULL,
    rule_version integer NOT NULL,
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (book, seq), UNIQUE (book, actor, request_id)
);
CREATE TABLE IF NOT EXISTS receipts (
    book text NOT NULL, vendor text NOT NULL, reference text NOT NULL,
    service_month text NOT NULL, cents bigint NOT NULL CHECK (cents > 0),
    seq bigint NOT NULL, PRIMARY KEY (book, vendor, reference),
    FOREIGN KEY (book, seq) REFERENCES events
);
CREATE TABLE IF NOT EXISTS revisions (
    book text NOT NULL, vendor text NOT NULL, reference text NOT NULL, seq bigint NOT NULL,
    cents bigint NOT NULL CHECK (cents >= 0), PRIMARY KEY (book,vendor,reference,seq),
    FOREIGN KEY (book,vendor,reference) REFERENCES receipts,
    FOREIGN KEY (book,seq) REFERENCES events
);
CREATE OR REPLACE VIEW current_receipts AS
    SELECT r.book,r.vendor,r.reference,r.service_month,r.seq,
           COALESCE((SELECT x.cents FROM revisions x WHERE (x.book,x.vendor,x.reference)=(r.book,r.vendor,r.reference)
                     ORDER BY x.seq DESC LIMIT 1),r.cents) AS cents
    FROM receipts r;
CREATE TABLE IF NOT EXISTS invoices (
    book text NOT NULL, vendor text NOT NULL, invoice text NOT NULL,
    reference text NOT NULL, cents bigint NOT NULL CHECK (cents >= 0),
    seq bigint NOT NULL, PRIMARY KEY (book, vendor, invoice), UNIQUE (book, vendor, reference),
    FOREIGN KEY (book, vendor, reference) REFERENCES receipts,
    FOREIGN KEY (book, seq) REFERENCES events
);
CREATE TABLE IF NOT EXISTS approvals (
    book text NOT NULL, vendor text NOT NULL, invoice text NOT NULL, seq bigint NOT NULL,
    PRIMARY KEY (book, vendor, invoice),
    FOREIGN KEY (book, vendor, invoice) REFERENCES invoices,
    FOREIGN KEY (book, seq) REFERENCES events
);
CREATE TABLE IF NOT EXISTS manifests (
    book text NOT NULL, month text NOT NULL, seq bigint NOT NULL, PRIMARY KEY (book, month, seq),
    FOREIGN KEY (book, seq) REFERENCES events
);
CREATE TABLE IF NOT EXISTS expected (
    book text NOT NULL, month text NOT NULL, vendor text NOT NULL, reference text NOT NULL,
    manifest_seq bigint NOT NULL, cents bigint NOT NULL CHECK (cents > 0), PRIMARY KEY (book, month, manifest_seq, vendor, reference),
    FOREIGN KEY (book, month, manifest_seq) REFERENCES manifests
);
-- Each transfer names both accounts. Any set of committed transfers balances by construction.
CREATE TABLE IF NOT EXISTS transfers (
    book text NOT NULL, seq bigint NOT NULL, line smallint NOT NULL,
    booked_month text NOT NULL, vendor text NOT NULL, reference text NOT NULL,
    debit text NOT NULL, credit text NOT NULL, cents bigint NOT NULL CHECK (cents > 0),
    CHECK (debit <> credit), PRIMARY KEY (book, seq, line),
    FOREIGN KEY (book, seq) REFERENCES events,
    FOREIGN KEY (book, vendor, reference) REFERENCES receipts
);
CREATE INDEX IF NOT EXISTS receipts_by_month ON receipts (book, service_month);
CREATE INDEX IF NOT EXISTS transfers_by_month ON transfers (book, booked_month, seq);
CREATE OR REPLACE FUNCTION reject_history_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'closebook history is append-only';
END $$;
DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['events','receipts','revisions','invoices','approvals','manifests','expected','transfers']
    LOOP
        IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = relation::regclass AND tgname = 'immutable') THEN
            EXECUTE format('CREATE TRIGGER immutable BEFORE UPDATE OR DELETE OR TRUNCATE ON %I FOR EACH STATEMENT EXECUTE FUNCTION reject_history_change()', relation);
        END IF;
    END LOOP;
END $$;
