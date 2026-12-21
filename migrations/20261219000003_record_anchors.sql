-- Optional until deployment has provisioned an independent archive and TSA.
-- Keep anchor policy separate from the application role and write receipts
-- only with the external worker role.
CREATE TABLE record_anchor_policy (
    tenant_id uuid PRIMARY KEY REFERENCES record_policy,
    max_delay_seconds integer NOT NULL CHECK(max_delay_seconds>0),
    max_pending bigint NOT NULL CHECK(max_pending>0)
);
CREATE TABLE record_anchor_receipts (
    tenant_id uuid NOT NULL,
    first_seq bigint NOT NULL CHECK(first_seq>0),
    last_seq bigint NOT NULL CHECK(last_seq>=first_seq),
    event_hash bytea NOT NULL CHECK(octet_length(event_hash)=32),
    receipt_hash text NOT NULL CHECK(receipt_hash ~ '^[a-f0-9]{64}$'),
    accepted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY(tenant_id,first_seq),
    UNIQUE(tenant_id,last_seq),
    FOREIGN KEY(tenant_id,last_seq) REFERENCES record_events(tenant_id,seq)
);
CREATE TRIGGER immutable_receipts BEFORE UPDATE OR DELETE OR TRUNCATE ON record_anchor_receipts
FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
