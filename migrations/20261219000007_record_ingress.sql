-- Keep untrusted HTTP metadata outside the authenticated record ledger.
-- Neither the URI nor any token, body or client-selected ID is retained.
CREATE TABLE record_ingress (
    tenant_id uuid NOT NULL REFERENCES record_policy,
    ingress_id uuid NOT NULL,
    phase text NOT NULL CHECK(phase IN ('received','response')),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    status smallint,
    PRIMARY KEY(tenant_id,ingress_id,phase),
    CHECK((phase='received' AND status IS NULL) OR
          (phase='response' AND status IS NOT NULL AND status BETWEEN 100 AND 599))
);
CREATE INDEX ingress_time ON record_ingress(tenant_id,recorded_at);
CREATE TRIGGER immutable_ingress BEFORE UPDATE OR DELETE OR TRUNCATE ON record_ingress
FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
