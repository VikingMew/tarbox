CREATE TABLE record_publications (
    tenant_id uuid NOT NULL REFERENCES record_policy,
    generation bigint NOT NULL CHECK(generation>0),
    policy_id uuid NOT NULL,
    statement jsonb NOT NULL,
    signature bytea NOT NULL CHECK(octet_length(signature)=64),
    published_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    publisher name NOT NULL DEFAULT session_user,
    PRIMARY KEY(tenant_id,generation),
    UNIQUE(tenant_id,policy_id)
);
CREATE TRIGGER immutable_publication BEFORE UPDATE OR DELETE OR TRUNCATE ON record_publications
FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
